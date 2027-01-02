//! Compact in-memory file index with parallel Rayon and SIMD search.
//!
//! [`MemoryIndex`] keeps the active file index in contiguous UTF-8 byte arenas paired with fixed-size metadata records,
//! eliminating per-entry heap fragmentation
//! and allowing `filefindd` to answer substring, exact, glob, regex, path, duplicate, and statistics
//! queries in milliseconds across hundreds of thousands of files
//! while persisting all mutations durably to `filefind.redb`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::time::SystemTime;

use anyhow::Result;
use cli_tools_common::system_time_to_unix_seconds;

use crate::database::schema::{StoredFile, unix_to_system_time};
use crate::database::search::lowercase_for_search;
use crate::database::{
    Database, DatabaseStats, DirectoryMoveOutcome, SimultaneousFileMove, SimultaneousMoveCounts, SnapshotVisitor,
    VolumeStats,
};
use crate::scope::{IndexScope, VolumeMount, find_most_specific_volume};
use crate::types::{FileEntry, IndexedVolume};

mod analytics;
mod rollup;
mod search;
mod web_search;

/// Minimum number of tombstoned entries before automatic arena compaction triggers.
const COMPACT_MIN_DEAD_ENTRIES: usize = 8_192;

/// Bytes reserved per entry in each name arena before a snapshot is loaded, a typical file name length.
const ARENA_NAME_BYTES_PER_ENTRY: usize = 24;

/// Bytes reserved per entry in each full path arena before a snapshot is loaded, a typical path length.
const ARENA_PATH_BYTES_PER_ENTRY: usize = 72;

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
    /// Sorted map from exact `full_path` to slot index in [`Self::entries`].
    ///
    /// The paths below a directory form contiguous ranges of it,
    /// so a subtree change visits only the entries of that subtree.
    by_path: BTreeMap<Box<str>, usize>,
    /// Secondary index from `(volume_id, mft_reference)` to live slot indices.
    by_mft: FastHashMap<(i64, u64), Vec<usize>>,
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

/// Hasher state of the maps the index builds and probes once per entry.
///
/// The keys are the user's own file names and references,
/// so the maps trade the flood resistance of the standard hasher for a hash
/// that costs a fraction of it on short strings and integers.
type FastHashState = foldhash::fast::RandomState;

/// Hash map with the fast hasher, for the per-entry maps of the index and its queries.
type FastHashMap<Key, Value> = HashMap<Key, Value, FastHashState>;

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

/// Field values of one entry on their way into the arenas, borrowed from a [`FileEntry`] or a stored row.
struct EntryFields<'a> {
    /// Database entry identifier, when assigned.
    id: Option<i64>,
    /// Owning volume identifier.
    volume_id: i64,
    /// Optional parent directory identifier.
    parent_id: Option<i64>,
    /// File or directory name.
    name: &'a str,
    /// Full path.
    full_path: &'a str,
    /// Whether the entry is a directory.
    is_directory: bool,
    /// File size in bytes.
    size: u64,
    /// Optional creation time as Unix seconds.
    created_time: Option<i64>,
    /// Optional modification time as Unix seconds.
    modified_time: Option<i64>,
    /// Optional NTFS MFT reference number.
    mft_reference: Option<u64>,
}

/// Fills a new [`MemoryIndex`] from the rows of one [`Database::read_snapshot`] pass.
///
/// The rows go straight into the arenas.
/// They arrive in the order the path index is sorted in, so that index is built once from all of them at the end,
/// which costs far less than inserting each path on its own.
struct SnapshotLoader {
    /// The index being filled, with an empty path index.
    index: MemoryIndex,
    /// Path index entries in arrival order.
    paths: Vec<(Box<str>, usize)>,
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
        let mut loader = SnapshotLoader {
            index: Self::new(),
            paths: Vec::new(),
        };
        database.read_snapshot(&mut loader)?;

        let SnapshotLoader { mut index, paths } = loader;
        index.by_path = paths.into_iter().collect();
        // A reload counts as two mutations, clearing the index and filling it again.
        index.generation = self.generation.wrapping_add(2);
        *self = index;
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
    pub const fn len(&self) -> usize {
        self.by_path.len()
    }

    /// Return whether the index contains no live entries.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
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

    /// Update the last USN checkpoint and scan timestamp of one volume, returning whether it is indexed.
    pub fn update_volume_usn(&mut self, volume_id: i64, usn: i64) -> bool {
        let Some(volume) = self.volumes.get_mut(&volume_id) else {
            return false;
        };
        volume.last_usn = Some(usn);
        volume.last_scan_time = Some(SystemTime::now());
        self.bump_generation();
        true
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
        if let Some(existing_slot) = self.by_path.remove(entry.full_path.as_str()) {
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
            if let Some(existing_slot) = self.by_path.remove(entry.full_path.as_str()) {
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
            if let Some(slot) = self.by_path.remove(path.as_str()) {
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
            if let Some(path_range) = self.entries.get(slot).map(|entry| entry.full_path) {
                let _ = self.by_path.remove(slice_arena(&self.full_paths, path_range));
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
                    if let Some(path_range) = self
                        .entries
                        .get(slot)
                        .filter(|entry| entry.alive)
                        .map(|entry| entry.full_path)
                    {
                        let _ = self.by_path.remove(slice_arena(&self.full_paths, path_range));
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
        // The slot each live entry moves to, by the slot it has before compaction.
        let mut new_slots: Vec<Option<usize>> = vec![None; self.entries.len()];

        for (entry, new_slot) in self.entries.iter().zip(&mut new_slots) {
            if !entry.alive {
                continue;
            }
            let name = push_arena(&mut new_names, slice_arena(&self.names, entry.name));
            let lower_name = push_arena(&mut new_lower_names, slice_arena(&self.lower_names, entry.lower_name));
            let full_path = push_arena(&mut new_full_paths, slice_arena(&self.full_paths, entry.full_path));
            let lower_full_path = push_arena(
                &mut new_lower_full_paths,
                slice_arena(&self.lower_full_paths, entry.lower_full_path),
            );

            *new_slot = Some(new_entries.len());
            new_entries.push(CompactEntry {
                name,
                lower_name,
                full_path,
                lower_full_path,
                ..*entry
            });
        }

        // Both lookup maps hold exactly the live entries, so they keep their keys and only renumber the slots.
        let renumber = |slot: &mut usize| {
            new_slots.get(*slot).copied().flatten().is_some_and(|new_slot| {
                *slot = new_slot;
                true
            })
        };
        self.by_path.retain(|_, slot| renumber(slot));
        self.by_mft.retain(|_, slots| {
            slots.retain_mut(renumber);
            !slots.is_empty()
        });

        self.entries = new_entries;
        self.names = new_names;
        self.lower_names = new_lower_names;
        self.full_paths = new_full_paths;
        self.lower_full_paths = new_lower_full_paths;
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
        let slot = self.push_slot(&EntryFields {
            id: entry.id,
            volume_id: entry.volume_id,
            parent_id: entry.parent_id,
            name: &entry.name,
            full_path: &entry.full_path,
            is_directory: entry.is_directory,
            size: entry.size,
            created_time: entry.created_time.map(system_time_to_unix_seconds),
            modified_time: entry.modified_time.map(system_time_to_unix_seconds),
            mft_reference: entry.mft_reference,
        });
        self.by_path.insert(entry.full_path.as_str().into(), slot);
    }

    /// Append one entry into the arenas, the MFT index, and the live counters, and return its slot.
    ///
    /// The caller adds the slot to [`Self::by_path`].
    fn push_slot(&mut self, fields: &EntryFields<'_>) -> usize {
        let name = push_arena(&mut self.names, fields.name);
        let lower_name = push_arena_lowercase(&mut self.lower_names, fields.name);
        let full_path = push_arena(&mut self.full_paths, fields.full_path);
        let lower_full_path = push_arena_lowercase(&mut self.lower_full_paths, fields.full_path);

        let slot = self.entries.len();
        self.entries.push(CompactEntry {
            id: fields.id,
            volume_id: fields.volume_id,
            parent_id: fields.parent_id,
            size: fields.size,
            created_time: fields.created_time,
            modified_time: fields.modified_time,
            mft_reference: fields.mft_reference,
            name,
            lower_name,
            full_path,
            lower_full_path,
            is_directory: fields.is_directory,
            alive: true,
        });

        if let Some(mft_reference) = fields.mft_reference {
            self.by_mft
                .entry((fields.volume_id, mft_reference))
                .or_default()
                .push(slot);
        }

        if fields.is_directory {
            self.live_directories += 1;
        } else {
            self.live_files += 1;
            self.total_size = self.total_size.saturating_add(fields.size);
        }
        slot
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

    /// Collect all live `full_path` keys equal to or strictly nested under `path_prefix`, in ascending order.
    ///
    /// A Unix path nests only below "/", since "\\" is a file name character there,
    /// and any other path nests below either separator.
    fn collect_subtree_paths(&self, path_prefix: &str) -> Vec<String> {
        if crate::scope::is_unix_path_key(path_prefix) {
            let trimmed = path_prefix.trim_end_matches('/');
            if trimmed.is_empty() {
                return self.paths_with_prefix("/").map(str::to_string).collect();
            }
            return self.collect_directory_paths(trimmed, &["/"]);
        }
        self.collect_directory_paths(path_prefix.trim_end_matches(['\\', '/']), &["/", "\\"])
    }

    /// Collect the path `directory` and every path that continues it with one of `separators`.
    ///
    /// `directory` has no trailing separator, and `separators` are in ascending order.
    /// A spelling of the directory with trailing separators is one of the continuing paths.
    fn collect_directory_paths(&self, directory: &str, separators: &[&str]) -> Vec<String> {
        let mut paths = Vec::new();
        if self.by_path.contains_key(directory) {
            paths.push(directory.to_string());
        }
        let mut child_prefix = String::with_capacity(directory.len() + 1);
        for separator in separators {
            child_prefix.clear();
            child_prefix.push_str(directory);
            child_prefix.push_str(separator);
            paths.extend(self.paths_with_prefix(&child_prefix).map(str::to_string));
        }
        paths
    }

    /// Iterate the live paths that start with `prefix`, which are contiguous in the sorted path index.
    fn paths_with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a str> {
        self.by_path
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .map(|(path, _)| path.as_ref())
            .take_while(move |path| path.starts_with(prefix))
    }

    /// Resolve the best matching volume ID for `path`.
    fn volume_id_for_path(&self, path: &str) -> Option<i64> {
        self.volume_for_path(path).map(|mount| mount.volume_id)
    }

    /// Resolve the best matching volume mount point for `path`.
    fn volume_for_path(&self, path: &str) -> Option<VolumeMount> {
        let mounts: Vec<VolumeMount> = self.volumes.values().filter_map(VolumeMount::from_volume).collect();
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

impl SnapshotVisitor for SnapshotLoader {
    fn begin(&mut self, revision: u64, volumes: Vec<IndexedVolume>, file_count: usize) {
        let index = &mut self.index;
        index.durable_revision = revision;
        for volume in volumes {
            if let Some(volume_id) = volume.id {
                index.volumes.insert(volume_id, volume);
            }
        }
        index.entries.reserve(file_count);
        index
            .names
            .reserve(file_count.saturating_mul(ARENA_NAME_BYTES_PER_ENTRY));
        index
            .lower_names
            .reserve(file_count.saturating_mul(ARENA_NAME_BYTES_PER_ENTRY));
        index
            .full_paths
            .reserve(file_count.saturating_mul(ARENA_PATH_BYTES_PER_ENTRY));
        index
            .lower_full_paths
            .reserve(file_count.saturating_mul(ARENA_PATH_BYTES_PER_ENTRY));
        self.paths.reserve(file_count);
    }

    fn file(&mut self, full_path: &str, file: StoredFile) {
        let slot = self.index.push_slot(&EntryFields {
            id: Some(file.id),
            volume_id: file.volume_id,
            parent_id: file.parent_id,
            name: &file.name,
            full_path,
            is_directory: file.is_directory,
            size: file.size,
            created_time: file.created_time.filter(|&seconds| seconds >= 0),
            modified_time: file.modified_time.filter(|&seconds| seconds >= 0),
            mft_reference: file.mft_reference,
        });
        self.paths.push((full_path.into(), slot));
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

/// Append the lowercase form of `text` that searches compare to `arena` and return its [`ArenaRange`].
///
/// ASCII text is copied and lowercased in place, a whole vector of bytes at a time.
#[inline]
fn push_arena_lowercase(arena: &mut String, text: &str) -> ArenaRange {
    let offset = arena.len();
    if text.is_ascii() {
        arena.push_str(text);
        if let Some(appended) = arena.get_mut(offset..) {
            appended.make_ascii_lowercase();
        }
    } else {
        arena.push_str(&lowercase_for_search(text));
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
    fn names_with_a_sigma_are_found_in_every_spelling_by_both_backends() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "/".into(), VolumeType::Local))
            .unwrap();
        let entries: Vec<FileEntry> = ["ΟΔΟΣ.txt", "ΟΔΟΣ 1.txt", "οδος.mp3", "other.txt"]
            .iter()
            .map(|name| FileEntry::new(volume_id, (*name).to_string(), format!("/data/{name}"), false))
            .collect();
        database.insert_files_batch(&entries).unwrap();
        let memory = MemoryIndex::load_from_database(&database).unwrap();
        let names = |files: Vec<FileEntry>| -> Vec<String> { files.into_iter().map(|file| file.name).collect() };

        for pattern in ["ΟΔΟΣ", "οδος", "οδοσ"] {
            let found = names(memory.search_by_name(pattern, 10));
            assert_eq!(found, ["ΟΔΟΣ 1.txt", "ΟΔΟΣ.txt", "οδος.mp3"], "{pattern}");
            assert_eq!(names(database.search_by_name(pattern, 10).unwrap()), found, "{pattern}");
            let patterns = [pattern.to_string(), "txt".to_string()];
            let found = names(memory.search_by_names_all(&patterns, 10));
            assert_eq!(found, ["ΟΔΟΣ 1.txt", "ΟΔΟΣ.txt"], "{pattern}");
            assert_eq!(names(database.search_by_names_all(&patterns, 10).unwrap()), found);
            let found = names(memory.search_by_path(pattern, 10));
            assert_eq!(found.len(), 3, "{pattern}");
            assert_eq!(names(database.search_by_path(pattern, 10).unwrap()), found);
            let page = memory
                .search_filtered(&crate::web_query::WebSearchFilter {
                    query: pattern.to_string(),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(page.total_matches, 3, "{pattern}");
        }
        for pattern in ["οδος*", "ΟΔΟΣ*", "οδοσ*"] {
            let found = names(memory.search_by_glob(pattern, 10));
            assert_eq!(found, ["ΟΔΟΣ 1.txt", "ΟΔΟΣ.txt", "οδος.mp3"], "{pattern}");
            assert_eq!(names(database.search_by_glob(pattern, 10).unwrap()), found);
            let patterns = [pattern.to_string()];
            assert_eq!(names(memory.search_by_globs_all(&patterns, 10)), found);
            assert_eq!(names(database.search_by_globs_all(&patterns, 10).unwrap()), found);
        }
        for name in ["οδος.txt", "ΟΔΟΣ.TXT", "οδοσ.txt"] {
            assert_eq!(names(memory.search_by_exact_name(name, 10)), ["ΟΔΟΣ.txt"], "{name}");
            assert_eq!(names(database.search_by_exact_name(name, 10).unwrap()), ["ΟΔΟΣ.txt"]);
        }
        assert_eq!(
            names(memory.search_by_name_with_case("οδος", true, 10)),
            ["οδος.mp3"],
            "a search with letter case keeps the two sigmas apart"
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

#[cfg(test)]
mod test_memory_index_path_index {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::types::VolumeType;

    /// Paths that share prefixes without nesting, nest under either separator, or only differ in trailing separators.
    const TRICKY_PATHS: [&str; 22] = [
        "C:",
        "C:\\",
        "C:\\a",
        "C:\\a\\",
        "C:\\a\\x",
        "C:\\a\\x\\deep.txt",
        "C:/a/y",
        "C:\\a/z",
        "C:\\a.b",
        "C:\\a b",
        "C:\\ab",
        "C:\\ab\\x",
        "C:\\A\\upper",
        "C:\\ä\\ö.txt",
        "D:\\a\\x",
        "\\\\nas\\share\\a",
        "\\\\nas\\share\\a\\x",
        "/",
        "/data/dir",
        "/data/dir/inside.txt",
        "/data/dir\\sibling.txt",
        "/data/dirx",
    ];

    /// Prefixes that hit, miss, and partly match the tricky paths, with and without trailing separators.
    const PREFIXES: [&str; 24] = [
        "",
        "C:",
        "C:\\",
        "C:/",
        "C:\\a",
        "C:\\a\\",
        "C:\\a/",
        "C:\\a\\\\",
        "C:/a",
        "C:\\a\\x",
        "C:\\a\\x\\deep.txt",
        "C:\\ab",
        "C:\\A",
        "C:\\ä",
        "C:\\missing",
        "D:",
        "E:\\a",
        "\\\\nas\\share",
        "\\\\nas\\share\\a\\",
        "/",
        "//",
        "/data/dir",
        "/data/dir/",
        "/data",
    ];

    fn entry(path: &str, reference: u64) -> FileEntry {
        let name = path.rsplit(['\\', '/']).next().unwrap_or(path).to_string();
        let mut entry = FileEntry::new(1, name, path.to_string(), reference.is_multiple_of(3));
        entry.size = reference * 10;
        entry.mft_reference = Some(reference);
        entry
    }

    fn tricky_index() -> MemoryIndex {
        let mut index = MemoryIndex::new();
        let entries: Vec<FileEntry> = TRICKY_PATHS
            .iter()
            .zip(1..)
            .map(|(path, reference)| entry(path, reference))
            .collect();
        index.upsert_files(&entries);
        index
    }

    /// The subtree paths found by checking every indexed path, the reference for the range lookups.
    fn scanned_subtree_paths(index: &MemoryIndex, path_prefix: &str) -> Vec<String> {
        let paths = index.by_path.keys().map(ToString::to_string);
        let mut matching: Vec<String> = if crate::scope::is_unix_path_key(path_prefix) {
            let trimmed = path_prefix.trim_end_matches('/');
            if trimmed.is_empty() {
                paths.filter(|path| path.starts_with('/')).collect()
            } else {
                let slash_prefix = format!("{trimmed}/");
                paths
                    .filter(|path| path == path_prefix || path == trimmed || path.starts_with(&slash_prefix))
                    .collect()
            }
        } else {
            let trimmed = path_prefix.trim_end_matches(['\\', '/']);
            let slash_prefix = format!("{trimmed}/");
            let backslash_prefix = format!("{trimmed}\\");
            paths
                .filter(|path| {
                    path == path_prefix
                        || path == trimmed
                        || path.starts_with(&slash_prefix)
                        || path.starts_with(&backslash_prefix)
                })
                .collect()
        };
        matching.sort();
        matching
    }

    #[test]
    fn subtree_paths_match_a_scan_of_every_path() {
        let index = tricky_index();
        for prefix in PREFIXES {
            let mut found = index.collect_subtree_paths(prefix);
            let unique_count = found.iter().collect::<HashSet<_>>().len();
            assert_eq!(unique_count, found.len(), "duplicate paths for prefix {prefix:?}");
            found.sort();
            assert_eq!(found, scanned_subtree_paths(&index, prefix), "prefix {prefix:?}");
        }
    }

    #[test]
    fn subtree_paths_match_a_scan_after_deletes_and_compaction() {
        let mut index = tricky_index();
        assert!(index.delete_file_by_path("C:\\a\\x"));
        assert!(index.delete_file_by_path("/data/dir"));
        for prefix in PREFIXES {
            let mut found = index.collect_subtree_paths(prefix);
            found.sort();
            assert_eq!(found, scanned_subtree_paths(&index, prefix), "prefix {prefix:?}");
        }
        index.compact();
        for prefix in PREFIXES {
            let mut found = index.collect_subtree_paths(prefix);
            found.sort();
            assert_eq!(
                found,
                scanned_subtree_paths(&index, prefix),
                "compacted, prefix {prefix:?}"
            );
        }
    }

    #[test]
    fn subtree_delete_keeps_siblings_that_share_the_prefix() {
        let mut index = tricky_index();
        assert_eq!(index.delete_files_under_path("C:\\a"), 5);
        for kept in ["C:\\a.b", "C:\\a b", "C:\\ab", "C:\\ab\\x", "C:\\A\\upper", "D:\\a\\x"] {
            assert!(index.contains_path(kept), "{kept} should be kept");
        }
        assert_eq!(index.delete_files_under_path("/data/dir"), 2);
        assert!(index.contains_path("/data/dir\\sibling.txt"));
        assert!(index.contains_path("/data/dirx"));
    }

    #[test]
    fn compaction_keeps_every_path_and_reference_lookup() {
        let mut index = tricky_index();
        let removed = ["C:\\a\\x", "C:\\ab", "/data/dir/inside.txt", "\\\\nas\\share\\a"];
        for path in removed {
            assert!(index.delete_file_by_path(path));
        }
        index.compact();

        assert_eq!(index.dead_entries, 0);
        assert_eq!(index.len(), TRICKY_PATHS.len() - removed.len());
        assert_eq!(index.entries.len(), index.len());
        for (path, reference) in TRICKY_PATHS.iter().zip(1..) {
            let found = index.get_file_by_path(path);
            if removed.contains(path) {
                assert!(found.is_none(), "{path} was removed");
                assert!(!index.by_mft.contains_key(&(1, reference)), "{path} keeps a reference");
            } else {
                assert_eq!(found, Some(entry(path, reference)), "{path}");
                let slots = index.by_mft.get(&(1, reference)).unwrap();
                assert_eq!(slots.len(), 1, "{path}");
                assert_eq!(index.full_path_str(&index.entries[slots[0]]), *path);
            }
        }
        assert_eq!(index.delete_files_by_mft_references(1, &[3, 4, 5]), 2);
        assert!(!index.contains_path("C:\\a"));
        assert!(!index.contains_path("C:\\a\\"));
    }

    #[test]
    fn snapshot_load_matches_upserting_every_stored_entry() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let entries: Vec<FileEntry> = TRICKY_PATHS
            .iter()
            .zip(1..)
            .map(|(path, reference)| {
                let mut stored = entry(path, reference);
                stored.volume_id = volume_id;
                stored.created_time = Some(UNIX_EPOCH + Duration::from_secs(reference * 1_000));
                stored.modified_time = reference
                    .is_multiple_of(2)
                    .then(|| UNIX_EPOCH + Duration::from_secs(reference));
                stored
            })
            .collect();
        database.insert_files_batch(&entries).unwrap();

        let loaded = MemoryIndex::load_from_database(&database).unwrap();

        let (revision, volumes, files) = database.load_snapshot_with_revision().unwrap();
        let mut upserted = MemoryIndex::new();
        upserted.set_volumes(volumes);
        upserted.upsert_files(&files);

        assert_eq!(loaded.durable_revision(), revision);
        assert_eq!(loaded.len(), TRICKY_PATHS.len());
        assert_eq!(loaded.get_all_volumes(), upserted.get_all_volumes());
        assert_eq!(loaded.get_stats(), upserted.get_stats());
        assert_eq!(loaded.get_all_volume_stats(), upserted.get_all_volume_stats());
        assert_eq!(
            loaded.search_by_path("", usize::MAX),
            upserted.search_by_path("", usize::MAX)
        );
        assert_eq!(loaded.find_duplicates(), upserted.find_duplicates());
        for file in &files {
            assert_eq!(loaded.get_file_by_path(&file.full_path).as_ref(), Some(file));
        }
        for prefix in PREFIXES {
            assert_eq!(
                loaded.collect_subtree_paths(prefix),
                upserted.collect_subtree_paths(prefix),
                "prefix {prefix:?}"
            );
        }
        let mut loaded = loaded;
        assert_eq!(loaded.delete_files_by_mft_references(volume_id, &[5, 6]), 2);
    }

    #[test]
    fn reload_replaces_the_contents_and_advances_the_generation_twice() {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let mut stored = entry("C:\\kept.txt", 7);
        stored.volume_id = volume_id;
        database.insert_files_batch(&[stored]).unwrap();

        let mut index = tricky_index();
        let generation = index.generation();
        index.reload_from_database(&database).unwrap();

        assert_eq!(index.generation(), generation + 2);
        assert_eq!(index.len(), 1);
        assert!(index.contains_path("C:\\kept.txt"));
        assert!(!index.contains_path("C:\\a"));
        assert_eq!(index.get_stats().volume_count, 1);
    }

    #[test]
    fn ascii_lowercase_is_appended_after_existing_arena_text() {
        let mut arena = String::from("Kept UPPER ");
        let ascii = push_arena_lowercase(&mut arena, "MiXeD.TXT");
        let unicode = push_arena_lowercase(&mut arena, "ÄÖ İ.Txt");
        assert_eq!(slice_arena(&arena, ascii), "mixed.txt");
        assert_eq!(slice_arena(&arena, unicode), "ÄÖ İ.Txt".to_lowercase());
        assert!(arena.starts_with("Kept UPPER "));
    }
}

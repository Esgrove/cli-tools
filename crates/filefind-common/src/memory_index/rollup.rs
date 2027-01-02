//! Directory rollup aggregation and drill-down listings over [`MemoryIndex`].

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use super::{FastHashMap, MemoryIndex};
use crate::types::IndexedVolume;
use crate::web_query::{
    DirectoryListQuery, DirectoryListing, DirectoryNode, DirectoryRollup, DirectoryRollupStats, WebSortDirection,
    WebSortField, build_breadcrumbs, compute_share_bps, normalize_directory_key, parent_directory_of,
};

/// Default maximum children returned by one directory listing.
const DEFAULT_DIRECTORY_LIST_LIMIT: usize = 500;

/// Intermediate per-directory totals accumulated before ancestor propagation.
struct RollupNode {
    /// Normalized lookup key for this directory.
    key: String,
    /// Accumulated rollup statistics for this directory.
    stats: DirectoryRollupStats,
    /// Number of direct non-directory files inside this directory.
    direct_files: u64,
    /// Number of direct indexed subdirectories inside this directory.
    direct_subdirs: u64,
}

impl MemoryIndex {
    /// Compute a full [`DirectoryRollup`] by accumulating direct parent totals
    /// and propagating each directory once up its ancestor chain.
    #[must_use]
    pub fn compute_directory_rollup(&self, volume_id: Option<i64>) -> DirectoryRollup {
        let mut dir_indices: FastHashMap<String, usize> = FastHashMap::default();
        let mut nodes: Vec<RollupNode> = Vec::new();

        for volume in self.volumes.values() {
            let Some(vid) = volume.id else {
                continue;
            };
            if volume_id.is_some() && volume_id != Some(vid) {
                continue;
            }
            let key = normalize_directory_key(&volume.mount_point);
            if !dir_indices.contains_key(&key) {
                let index = nodes.len();
                dir_indices.insert(key.clone(), index);
                nodes.push(RollupNode {
                    key,
                    stats: DirectoryRollupStats {
                        display_path: volume.mount_point.clone(),
                        volume_id: vid,
                        ..DirectoryRollupStats::default()
                    },
                    direct_files: 0,
                    direct_subdirs: 0,
                });
            }
        }

        // Cache the previous file's immediate parent index so sibling files skip the HashMap lookup.
        let mut last_parent_index: Option<usize> = None;

        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }

            let full_path = self.full_path_str(entry);
            let lower_full_path = self.lower_full_path_str(entry);

            if entry.is_directory {
                let dir_key = normalize_directory_key_with_lower(full_path, lower_full_path);
                ensure_directory_node(&mut dir_indices, &mut nodes, dir_key, full_path, entry.volume_id);

                if let Some(parent_key) = parent_directory_key(full_path, lower_full_path) {
                    let parent_index = lookup_or_insert_parent(
                        &mut dir_indices,
                        &mut nodes,
                        last_parent_index,
                        parent_key,
                        full_path,
                        entry.volume_id,
                    );
                    last_parent_index = Some(parent_index);
                    if let Some(parent_node) = nodes.get_mut(parent_index) {
                        parent_node.direct_subdirs += 1;
                        parent_node.stats.directory_count += 1;
                    }
                }
            } else if let Some(parent_key) = parent_directory_key(full_path, lower_full_path) {
                let parent_index = lookup_or_insert_parent(
                    &mut dir_indices,
                    &mut nodes,
                    last_parent_index,
                    parent_key,
                    full_path,
                    entry.volume_id,
                );
                last_parent_index = Some(parent_index);
                if let Some(parent_node) = nodes.get_mut(parent_index) {
                    parent_node.stats.direct_bytes = parent_node.stats.direct_bytes.saturating_add(entry.size);
                    parent_node.stats.recursive_bytes = parent_node.stats.recursive_bytes.saturating_add(entry.size);
                    parent_node.direct_files += 1;
                    parent_node.stats.file_count += 1;
                }
            }
        }

        // Propagate each directory's direct totals once up its ancestor chain (`O(M * depth)`).
        propagate_direct_totals_to_ancestors(&mut dir_indices, &mut nodes);

        let mut directories: HashMap<String, DirectoryRollupStats> = HashMap::with_capacity(nodes.len());
        for node in nodes {
            directories.insert(node.key, node.stats);
        }

        DirectoryRollup {
            generation: self.generation,
            volume_id,
            directories,
        }
    }

    /// List one directory level (or all top-level volumes when `query.path` is `None`),
    /// computing a fresh [`DirectoryRollup`] on demand.
    #[must_use]
    pub fn list_directory(&self, query: &DirectoryListQuery) -> DirectoryListing {
        let rollup = self.compute_directory_rollup(query.volume_id);
        self.list_directory_with_rollup(query, &rollup)
    }

    /// List one directory level using a precomputed [`DirectoryRollup`].
    #[must_use]
    pub fn list_directory_with_rollup(&self, query: &DirectoryListQuery, rollup: &DirectoryRollup) -> DirectoryListing {
        let limit = if query.limit == 0 {
            DEFAULT_DIRECTORY_LIST_LIMIT
        } else {
            query.limit.min(2_000)
        };

        let Some(raw_target) = query.path.as_deref().map(str::trim).filter(|value| !value.is_empty()) else {
            return self.list_root_volumes(query, rollup, limit);
        };

        let target_key = normalize_directory_key(raw_target);
        let current_stats = rollup.directories.get(&target_key);
        let display_current = current_stats.map_or_else(|| raw_target.to_string(), |stats| stats.display_path.clone());
        let total_bytes = current_stats.map_or(0, |stats| stats.recursive_bytes);
        let total_files = current_stats.map_or(0, |stats| stats.file_count);
        let total_directories = current_stats.map_or(0, |stats| stats.directory_count);
        let resolved_volume_id = query
            .volume_id
            .or_else(|| current_stats.map(|stats| stats.volume_id))
            .or_else(|| self.volume_id_for_path(&display_current));

        let mut seen_directories: HashSet<String> = HashSet::new();
        let mut children =
            self.collect_indexed_children(&target_key, query.volume_id, total_bytes, rollup, &mut seen_directories);
        append_virtual_rollup_children(
            &target_key,
            query.volume_id,
            total_bytes,
            rollup,
            &mut seen_directories,
            &mut children,
        );

        sort_directory_nodes(&mut children, query.sort_by, query.sort_dir);
        let total_children = children.len();
        children.truncate(limit);

        DirectoryListing {
            parent_path: parent_directory_of(&display_current),
            breadcrumbs: build_breadcrumbs(&display_current),
            current_path: Some(display_current),
            volume_id: resolved_volume_id,
            total_bytes,
            total_files,
            total_directories,
            children,
            total_children,
        }
    }

    /// Collect direct indexed file and directory children under `target_key`.
    fn collect_indexed_children(
        &self,
        target_key: &str,
        volume_id: Option<i64>,
        parent_total_bytes: u64,
        rollup: &DirectoryRollup,
        seen_directories: &mut HashSet<String>,
    ) -> Vec<DirectoryNode> {
        let mut children = Vec::new();
        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }
            let full_path = self.full_path_str(entry);
            let lower_full_path = self.lower_full_path_str(entry);
            let Some(parent_key) = parent_directory_key(full_path, lower_full_path) else {
                continue;
            };
            if parent_key.as_ref() != target_key {
                continue;
            }

            if entry.is_directory {
                let child_key = normalize_directory_key_with_lower(full_path, lower_full_path).into_owned();
                if !seen_directories.insert(child_key.clone()) {
                    continue;
                }
                let child_stats = rollup.directories.get(&child_key);
                let recursive_bytes = child_stats.map_or(0, |stats| stats.recursive_bytes);
                children.push(DirectoryNode {
                    name: self.name_str(entry).to_string(),
                    full_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    is_directory: true,
                    size: recursive_bytes,
                    direct_bytes: child_stats.map_or(0, |stats| stats.direct_bytes),
                    file_count: child_stats.map_or(0, |stats| stats.file_count),
                    directory_count: child_stats.map_or(0, |stats| stats.directory_count),
                    modified_unix: entry.modified_time,
                    share_bps: compute_share_bps(recursive_bytes, parent_total_bytes),
                });
            } else {
                children.push(DirectoryNode {
                    name: self.name_str(entry).to_string(),
                    full_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    is_directory: false,
                    size: entry.size,
                    direct_bytes: entry.size,
                    file_count: 1,
                    directory_count: 0,
                    modified_unix: entry.modified_time,
                    share_bps: compute_share_bps(entry.size, parent_total_bytes),
                });
            }
        }
        children
    }

    /// List all indexed top-level volumes with their rolled-up sizes.
    fn list_root_volumes(
        &self,
        query: &DirectoryListQuery,
        rollup: &DirectoryRollup,
        limit: usize,
    ) -> DirectoryListing {
        let mut children: Vec<DirectoryNode> = Vec::new();
        let mut total_bytes = 0u64;
        let mut total_files = 0u64;
        let mut total_directories = 0u64;

        let volumes: Vec<IndexedVolume> = self
            .get_all_volumes()
            .into_iter()
            .filter(|volume| volume.id.is_some() && (query.volume_id.is_none() || query.volume_id == volume.id))
            .collect();
        let mount_keys: Vec<String> = volumes
            .iter()
            .map(|volume| normalize_directory_key(&volume.mount_point))
            .collect();
        let mut seen_mount_keys: HashSet<String> = HashSet::new();
        for volume in volumes {
            let Some(vid) = volume.id else {
                continue;
            };
            let key = normalize_directory_key(&volume.mount_point);
            // The totals of a mount point cover everything below it, so only the outermost ones are added up.
            let is_outermost = !mount_keys.iter().any(|mount_key| is_key_below(&key, mount_key));
            let counts_in_totals = seen_mount_keys.insert(key.clone()) && is_outermost;
            let stats = rollup.directories.get(&key);
            let vol_bytes = stats.map_or(0, |item| item.recursive_bytes);
            let vol_direct = stats.map_or(0, |item| item.direct_bytes);
            let vol_files = stats.map_or(0, |item| item.file_count);
            let vol_dirs = stats.map_or(0, |item| item.directory_count);

            if counts_in_totals {
                total_bytes = total_bytes.saturating_add(vol_bytes);
                total_files = total_files.saturating_add(vol_files);
                total_directories = total_directories.saturating_add(vol_dirs);
            }

            let label = match volume.label.as_deref().filter(|value| !value.trim().is_empty()) {
                Some(volume_label) => format!("{} ({volume_label})", volume.mount_point),
                None => volume.mount_point.clone(),
            };

            children.push(DirectoryNode {
                name: label,
                full_path: volume.mount_point,
                volume_id: vid,
                is_directory: true,
                size: vol_bytes,
                direct_bytes: vol_direct,
                file_count: vol_files,
                directory_count: vol_dirs,
                modified_unix: None,
                share_bps: 0,
            });
        }

        // Fall back to top-level rollup roots if entries exist without matching volume mount records.
        if children.is_empty() {
            for (key, stats) in &rollup.directories {
                if parent_directory_of(&stats.display_path).is_some() || seen_mount_keys.contains(key) {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(stats.recursive_bytes);
                total_files = total_files.saturating_add(stats.file_count);
                total_directories = total_directories.saturating_add(stats.directory_count);
                children.push(DirectoryNode {
                    name: stats.display_path.clone(),
                    full_path: stats.display_path.clone(),
                    volume_id: stats.volume_id,
                    is_directory: true,
                    size: stats.recursive_bytes,
                    direct_bytes: stats.direct_bytes,
                    file_count: stats.file_count,
                    directory_count: stats.directory_count,
                    modified_unix: None,
                    share_bps: 0,
                });
            }
        }

        for child in &mut children {
            child.share_bps = compute_share_bps(child.size, total_bytes);
        }

        sort_directory_nodes(&mut children, query.sort_by, query.sort_dir);
        let total_children = children.len();
        children.truncate(limit);

        DirectoryListing {
            current_path: None,
            volume_id: query.volume_id,
            parent_path: None,
            breadcrumbs: Vec::new(),
            total_bytes,
            total_files,
            total_directories,
            children,
            total_children,
        }
    }
}

/// Return the file extension slice (without leading `.`) from a file name without allocating.
///
/// Leading-dot dotfiles without another dot (such as `.gitignore`) return `""`.
pub(super) fn extension_slice(file_name: &str) -> &str {
    let Some(dot_index) = file_name.rfind('.') else {
        return "";
    };
    if dot_index == 0 {
        return "";
    }
    file_name.get(dot_index + 1..).unwrap_or("")
}

/// Return whether the normalized directory `key` is strictly below the normalized `ancestor_key`.
pub(super) fn is_key_below(key: &str, ancestor_key: &str) -> bool {
    key.strip_prefix(ancestor_key.trim_end_matches(['\\', '/']))
        .and_then(|rest| rest.strip_prefix(['\\', '/']))
        .is_some_and(|rest| !rest.is_empty())
}

/// Extract a concise display name from a directory path.
pub(super) fn display_name_for_path(path: &str) -> String {
    if crate::scope::is_unix_path_key(path) {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        return trimmed
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .unwrap_or(path)
            .to_string();
    }
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return "/".to_string();
    }
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_string()
}

/// Ensure a directory node exists for `dir_key`, filling an empty `display_path` if present.
fn ensure_directory_node(
    dir_indices: &mut FastHashMap<String, usize>,
    nodes: &mut Vec<RollupNode>,
    dir_key: Cow<'_, str>,
    full_path: &str,
    volume_id: i64,
) {
    if let Some(&index) = dir_indices.get(dir_key.as_ref()) {
        if let Some(node) = nodes.get_mut(index)
            && node.stats.display_path.is_empty()
        {
            node.stats.display_path = full_path.to_string();
        }
    } else {
        let index = nodes.len();
        let owned_key = dir_key.into_owned();
        dir_indices.insert(owned_key.clone(), index);
        nodes.push(RollupNode {
            key: owned_key,
            stats: DirectoryRollupStats {
                display_path: full_path.to_string(),
                volume_id,
                ..DirectoryRollupStats::default()
            },
            direct_files: 0,
            direct_subdirs: 0,
        });
    }
}

/// Propagate each directory's direct bytes, file counts, and subdirectory counts once up its ancestor chain.
fn propagate_direct_totals_to_ancestors(dir_indices: &mut FastHashMap<String, usize>, nodes: &mut Vec<RollupNode>) {
    let direct_node_count = nodes.len();
    for index in 0..direct_node_count {
        let (direct_bytes, direct_files, direct_subdirs, node_volume_id, display_path) = {
            let Some(node) = nodes.get(index) else {
                continue;
            };
            if node.stats.direct_bytes == 0 && node.direct_files == 0 && node.direct_subdirs == 0 {
                continue;
            }
            (
                node.stats.direct_bytes,
                node.direct_files,
                node.direct_subdirs,
                node.stats.volume_id,
                node.stats.display_path.clone(),
            )
        };

        let mut ancestor = parent_directory_of(&display_path);
        while let Some(parent_path) = ancestor {
            let parent_key = normalize_directory_key(&parent_path);
            let parent_index = if let Some(&existing_index) = dir_indices.get(&parent_key) {
                existing_index
            } else {
                let new_index = nodes.len();
                dir_indices.insert(parent_key.clone(), new_index);
                nodes.push(RollupNode {
                    key: parent_key,
                    stats: DirectoryRollupStats {
                        display_path: parent_path.clone(),
                        volume_id: node_volume_id,
                        ..DirectoryRollupStats::default()
                    },
                    direct_files: 0,
                    direct_subdirs: 0,
                });
                new_index
            };
            if let Some(parent_node) = nodes.get_mut(parent_index) {
                parent_node.stats.recursive_bytes = parent_node.stats.recursive_bytes.saturating_add(direct_bytes);
                parent_node.stats.file_count += direct_files;
                parent_node.stats.directory_count += direct_subdirs;
            }
            ancestor = parent_directory_of(&parent_path);
        }
    }
}

/// Look up or insert a directory node for `parent_key`, checking `last_parent_index` first
/// so consecutive sibling entries avoid hashing.
fn lookup_or_insert_parent(
    dir_indices: &mut FastHashMap<String, usize>,
    nodes: &mut Vec<RollupNode>,
    last_parent_index: Option<usize>,
    parent_key: Cow<'_, str>,
    entry_full_path: &str,
    volume_id: i64,
) -> usize {
    if let Some(cached_index) = last_parent_index
        && nodes
            .get(cached_index)
            .is_some_and(|node| node.key == parent_key.as_ref())
    {
        return cached_index;
    }
    if let Some(&existing_index) = dir_indices.get(parent_key.as_ref()) {
        return existing_index;
    }
    let new_index = nodes.len();
    let owned_key = parent_key.into_owned();
    let display_path = parent_directory_of(entry_full_path).unwrap_or_else(|| owned_key.clone());
    dir_indices.insert(owned_key.clone(), new_index);
    nodes.push(RollupNode {
        key: owned_key,
        stats: DirectoryRollupStats {
            display_path,
            volume_id,
            ..DirectoryRollupStats::default()
        },
        direct_files: 0,
        direct_subdirs: 0,
    });
    new_index
}

/// Return whether `text` is a two-byte Windows drive prefix such as `"c:"`.
const fn is_bare_drive_prefix(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
}

/// Normalize a directory path into a rollup key without allocating for Unix paths or ASCII Windows paths.
fn normalize_directory_key_with_lower<'a>(full_path: &'a str, lower_path: &'a str) -> Cow<'a, str> {
    let trimmed = full_path.trim();
    if trimmed == "/" {
        return Cow::Borrowed("/");
    }
    if crate::scope::is_unix_path_key(trimmed) {
        let without_trailing = trimmed.trim_end_matches('/');
        if without_trailing.is_empty() {
            return Cow::Borrowed("/");
        }
        return Cow::Borrowed(without_trailing);
    }
    if !full_path.is_ascii() {
        return Cow::Owned(normalize_directory_key(full_path));
    }
    normalize_lower_directory_key_ascii(lower_path)
}

/// Normalize an already-lowercased ASCII path slice into a rollup directory key.
fn normalize_lower_directory_key_ascii(lower_path: &str) -> Cow<'_, str> {
    let trimmed = lower_path.trim();
    if trimmed == "/" {
        return Cow::Borrowed("/");
    }
    if crate::scope::is_unix_path_key(trimmed) {
        let without_trailing = trimmed.trim_end_matches('/');
        if without_trailing.is_empty() {
            return Cow::Borrowed("/");
        }
        return Cow::Borrowed(without_trailing);
    }
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    if without_trailing.is_empty() {
        return Cow::Borrowed("/");
    }
    if is_bare_drive_prefix(without_trailing) {
        if let Some(with_backslash) = trimmed.get(..3)
            && with_backslash.as_bytes().get(2) == Some(&b'\\')
        {
            return Cow::Borrowed(with_backslash);
        }
        return Cow::Owned(format!("{without_trailing}\\"));
    }
    Cow::Borrowed(without_trailing)
}

/// Return the normalized directory key of `full_path`'s immediate parent without allocating for Unix paths
/// or ASCII Windows paths, matching `parent_directory_of(full_path).map(|parent| normalize_directory_key(&parent))`.
fn parent_directory_key<'a>(full_path: &'a str, lower_full_path: &'a str) -> Option<Cow<'a, str>> {
    let trimmed_full = full_path.trim();
    if trimmed_full.is_empty() || trimmed_full == "/" {
        return None;
    }
    if crate::scope::is_unix_path_key(trimmed_full) {
        let without_trailing = trimmed_full.trim_end_matches('/');
        if without_trailing.is_empty() {
            return None;
        }
        let split_index = without_trailing.rfind('/')?;
        if split_index == 0 {
            return Some(Cow::Borrowed("/"));
        }
        let parent = without_trailing.get(..split_index)?.trim().trim_end_matches('/');
        if parent.is_empty() {
            return Some(Cow::Borrowed("/"));
        }
        return Some(Cow::Borrowed(parent));
    }

    if !full_path.is_ascii() {
        return parent_directory_of(full_path).map(|parent| Cow::Owned(normalize_directory_key(&parent)));
    }
    let trimmed = lower_full_path.trim();
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    if without_trailing.is_empty() || is_bare_drive_prefix(without_trailing) {
        return None;
    }
    if let Some(unc_rest) = without_trailing.strip_prefix(r"\\")
        && unc_rest.bytes().filter(|&byte| byte == b'\\').count() <= 1
    {
        return None;
    }

    let split_index = without_trailing.rfind(['\\', '/'])?;
    if split_index == 0 {
        return Some(Cow::Borrowed("/"));
    }
    let parent = without_trailing.get(..split_index)?;
    if is_bare_drive_prefix(parent) {
        if without_trailing.as_bytes().get(split_index) == Some(&b'\\')
            && let Some(drive_root) = without_trailing.get(..=split_index)
        {
            return Some(Cow::Borrowed(drive_root));
        }
        return Some(Cow::Owned(format!("{parent}\\")));
    }
    Some(normalize_lower_directory_key_ascii(parent))
}

/// Append intermediate rollup directories whose parent matches `target_key`
/// when no explicit directory entry was indexed for them.
fn append_virtual_rollup_children(
    target_key: &str,
    volume_id: Option<i64>,
    parent_total_bytes: u64,
    rollup: &DirectoryRollup,
    seen_directories: &mut HashSet<String>,
    children: &mut Vec<DirectoryNode>,
) {
    for (dir_key, stats) in &rollup.directories {
        if dir_key == target_key || seen_directories.contains(dir_key) {
            continue;
        }
        if volume_id.is_some() && volume_id != Some(stats.volume_id) {
            continue;
        }
        let Some(parent_key) = parent_directory_key(&stats.display_path, dir_key) else {
            continue;
        };
        if parent_key.as_ref() != target_key {
            continue;
        }
        seen_directories.insert(dir_key.clone());
        children.push(DirectoryNode {
            name: display_name_for_path(&stats.display_path),
            full_path: stats.display_path.clone(),
            volume_id: stats.volume_id,
            is_directory: true,
            size: stats.recursive_bytes,
            direct_bytes: stats.direct_bytes,
            file_count: stats.file_count,
            directory_count: stats.directory_count,
            modified_unix: None,
            share_bps: compute_share_bps(stats.recursive_bytes, parent_total_bytes),
        });
    }
}

/// Compare two strings case-insensitively without allocating when both are ASCII.
fn cmp_lowercase(left: &str, right: &str) -> Ordering {
    if left.is_ascii() && right.is_ascii() {
        cmp_ascii_lowercase(left, right)
    } else {
        left.to_lowercase().cmp(&right.to_lowercase())
    }
}

/// Compare two strings by ASCII-lowercased bytes without allocating.
fn cmp_ascii_lowercase(left: &str, right: &str) -> Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// Sort [`DirectoryNode`] items according to `sort_by` and `sort_dir`.
fn sort_directory_nodes(nodes: &mut [DirectoryNode], sort_by: WebSortField, sort_dir: WebSortDirection) {
    nodes.sort_by(|left, right| {
        let ordering = match sort_by {
            WebSortField::Name => {
                cmp_lowercase(&left.name, &right.name).then_with(|| left.full_path.cmp(&right.full_path))
            }
            WebSortField::Size => left
                .size
                .cmp(&right.size)
                .then_with(|| cmp_lowercase(&left.name, &right.name)),
            WebSortField::Modified => left
                .modified_unix
                .cmp(&right.modified_unix)
                .then_with(|| cmp_lowercase(&left.name, &right.name)),
            WebSortField::Path => cmp_lowercase(&left.full_path, &right.full_path),
            WebSortField::Extension => cmp_ascii_lowercase(extension_slice(&left.name), extension_slice(&right.name))
                .then_with(|| cmp_lowercase(&left.name, &right.name)),
        };
        match sort_dir {
            WebSortDirection::Asc => ordering,
            WebSortDirection::Desc => ordering.reverse(),
        }
    });
}

#[cfg(test)]
mod test_root_volume_totals {
    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// An index with one volume per mount point, each with a directory that holds one file of the given size.
    fn index_of_volumes(volumes: &[(&str, u64)]) -> MemoryIndex {
        let mut index = MemoryIndex::new();
        for (&(mount_point, size), volume_id) in volumes.iter().zip(1..) {
            let mut volume = IndexedVolume::new(format!("VOL{volume_id}"), mount_point.to_string(), VolumeType::Ntfs);
            volume.id = Some(volume_id);
            index.upsert_volume(volume);
            let directory = format!(r"{}\data{volume_id}", mount_point.trim_end_matches('\\'));
            let mut file = FileEntry::new(volume_id, "file.bin".into(), format!(r"{directory}\file.bin"), false);
            file.size = size;
            index.upsert_files(&[
                FileEntry::new(volume_id, format!("data{volume_id}"), directory, true),
                file,
            ]);
        }
        index
    }

    fn root_listing(index: &MemoryIndex, volume_id: Option<i64>) -> DirectoryListing {
        index.list_directory(&DirectoryListQuery {
            volume_id,
            ..DirectoryListQuery::default()
        })
    }

    #[test]
    fn a_volume_inside_another_one_counts_once() {
        let index = index_of_volumes(&[(r"E:\", 100), (r"E:\Photos", 30), (r"F:\", 7)]);

        let listing = root_listing(&index, None);

        assert_eq!(listing.total_children, 3);
        assert_eq!(
            (listing.total_bytes, listing.total_files, listing.total_directories),
            (137, 3, 3)
        );
        let inner = listing
            .children
            .iter()
            .find(|child| child.full_path == r"E:\Photos")
            .unwrap();
        assert_eq!((inner.size, inner.file_count), (30, 1));

        let inner_only = root_listing(&index, Some(2));
        assert_eq!((inner_only.total_bytes, inner_only.total_files), (30, 1));
    }

    #[test]
    fn two_volumes_at_one_mount_point_count_once() {
        let index = index_of_volumes(&[(r"E:\", 100), (r"E:\", 30)]);
        let listing = root_listing(&index, None);
        assert_eq!((listing.total_bytes, listing.total_files), (130, 2));
    }

    #[test]
    fn a_sibling_that_shares_the_name_prefix_is_not_inside() {
        let index = index_of_volumes(&[(r"E:\Photos", 100), (r"E:\Photos2", 30)]);
        let listing = root_listing(&index, None);
        assert_eq!((listing.total_bytes, listing.total_files), (130, 2));
    }
}

#[cfg(test)]
mod test_memory_index_rollup {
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
    fn directory_rollup_and_drill_down_include_virtual_intermediate_directories() {
        let index = sample_index();
        let rollup = index.compute_directory_rollup(None);

        // Root view lists both volumes sorted by descending size.
        let root_listing = index.list_directory_with_rollup(&DirectoryListQuery::default(), &rollup);
        assert_eq!(root_listing.children.len(), 2);
        assert_eq!(root_listing.children[0].full_path, r"C:\");
        assert_eq!(root_listing.children[0].size, 5_500_064_000);
        assert_eq!(root_listing.children[1].full_path, r"D:\");
        assert_eq!(root_listing.children[1].size, 22_000);

        // Drilling into D:\Code finds both main.rs and the virtual "backup" directory.
        let code_listing = index.list_directory_with_rollup(
            &DirectoryListQuery {
                path: Some(r"D:\Code".to_string()),
                ..DirectoryListQuery::default()
            },
            &rollup,
        );
        assert_eq!(code_listing.total_bytes, 22_000);
        assert_eq!(code_listing.parent_path.as_deref(), Some(r"D:\"));
        assert_eq!(code_listing.children.len(), 2);
        assert_eq!(code_listing.children[0].name, "main.rs");
        assert_eq!(code_listing.children[1].name, "backup");
        assert!(code_listing.children[1].is_directory);
        assert_eq!(code_listing.children[1].size, 10_000);
    }

    #[test]
    fn display_name_for_path_handles_unix_and_windows_roots() {
        assert_eq!(display_name_for_path("/"), "/");
        assert_eq!(display_name_for_path("/media/movies"), "movies");
        assert_eq!(display_name_for_path(r"C:\"), "C:");
        assert_eq!(display_name_for_path(r"C:\Media"), "Media");
    }

    #[test]
    fn fast_directory_key_helpers_match_reference_on_edge_cases() {
        let paths = [
            "",
            "/",
            "///",
            "/a",
            "/a/b/c",
            "/a//b",
            "/a /b",
            r"C:\",
            "C:/",
            "C:",
            r"C:\a",
            "C:/a",
            r"C:\\a",
            r"C:\Movies\Subtitles\matrix.srt",
            r"\\nas\share",
            r"\\nas\share\sub",
            r"\\nas\share\sub\file.mkv",
            "relative/path/file.txt",
            "plain_file",
            r"  C:\Dir\File.txt  ",
            r"C:\ΑΒΣ\file.txt",
            "/media/ΑΒΣ/clip.mkv",
        ];

        for path in paths {
            let lower = path.to_lowercase();
            assert_eq!(
                normalize_directory_key_with_lower(path, &lower).as_ref(),
                normalize_directory_key(path),
                "normalize mismatch for {path:?}"
            );
            assert_eq!(
                parent_directory_key(path, &lower).as_deref(),
                parent_directory_of(path)
                    .map(|parent| normalize_directory_key(&parent))
                    .as_deref(),
                "parent key mismatch for {path:?}"
            );
        }
    }

    #[test]
    fn two_pass_rollup_matches_nested_virtual_and_indexed_directories() {
        let mut index = sample_index();
        let now = 1_750_000_000i64;
        // Add an indexed directory under an unindexed virtual parent and an empty directory.
        index.upsert_files(&[
            make_entry(2, r"D:\VirtualParent\IndexedChild", "IndexedChild", 0, true, now),
            make_entry(2, r"D:\Code\EmptyDir", "EmptyDir", 0, true, now),
            make_entry(2, r"d:\code\UPPER.rs", "UPPER.rs", 500, false, now),
        ]);

        let rollup = index.compute_directory_rollup(None);
        let d_root = rollup.directories.get(r"d:\").unwrap();
        assert_eq!(d_root.recursive_bytes, 22_500);
        assert_eq!(d_root.file_count, 3);
        // Indexed dirs under D:\ are: Code, EmptyDir, IndexedChild (VirtualParent and backup are virtual).
        assert_eq!(d_root.directory_count, 3);

        let virtual_parent = rollup.directories.get(r"d:\virtualparent").unwrap();
        assert_eq!(virtual_parent.directory_count, 1);
        assert_eq!(virtual_parent.file_count, 0);

        let code = rollup.directories.get(r"d:\code").unwrap();
        assert_eq!(code.direct_bytes, 12_500);
        assert_eq!(code.recursive_bytes, 22_500);
        assert_eq!(code.file_count, 3);
        assert_eq!(code.directory_count, 1);
    }

    #[test]
    fn unix_explorer_keeps_case_distinct_directories_and_totals_separate() {
        let mut db = crate::Database::open_in_memory().unwrap();
        let volume_id = db
            .upsert_volume(&IndexedVolume::new("UNIX".into(), "/r".into(), VolumeType::Local))
            .unwrap();
        let mut upper = FileEntry::new(volume_id, "A.txt".to_string(), "/r/A/A.txt".to_string(), false);
        upper.size = 100;
        let mut lower = FileEntry::new(volume_id, "a.txt".to_string(), "/r/a/a.txt".to_string(), false);
        lower.size = 250;
        db.insert_files_batch(&[
            FileEntry::new(volume_id, "r".to_string(), "/r".to_string(), true),
            FileEntry::new(volume_id, "A".to_string(), "/r/A".to_string(), true),
            FileEntry::new(volume_id, "a".to_string(), "/r/a".to_string(), true),
            upper,
            lower,
        ])
        .unwrap();
        let index = MemoryIndex::load_from_database(&db).unwrap();

        let list = |path: &str| {
            index.list_directory(&DirectoryListQuery {
                path: Some(path.to_string()),
                volume_id: Some(volume_id),
                sort_by: WebSortField::Name,
                sort_dir: WebSortDirection::Asc,
                ..DirectoryListQuery::default()
            })
        };

        let root_listing = list("/r");
        let child_paths: Vec<&str> = root_listing
            .children
            .iter()
            .map(|node| node.full_path.as_str())
            .collect();
        assert_eq!(child_paths, vec!["/r/A", "/r/a"]);
        assert_eq!(root_listing.children[0].size, 100);
        assert_eq!(root_listing.children[1].size, 250);

        let upper_listing = list("/r/A");
        assert_eq!(upper_listing.children.len(), 1);
        assert_eq!(upper_listing.children[0].full_path, "/r/A/A.txt");
        assert_eq!(upper_listing.total_bytes, 100);

        let lower_listing = list("/r/a");
        assert_eq!(lower_listing.children.len(), 1);
        assert_eq!(lower_listing.children[0].full_path, "/r/a/a.txt");
        assert_eq!(lower_listing.total_bytes, 250);
    }
}

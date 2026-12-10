//! Directory rollup aggregation and drill-down listings over [`MemoryIndex`].

use std::collections::{HashMap, HashSet};

use super::MemoryIndex;
use crate::web_query::{
    DirectoryListQuery, DirectoryListing, DirectoryNode, DirectoryRollup, DirectoryRollupStats, WebSortDirection,
    WebSortField, build_breadcrumbs, compute_share_bps, extract_extension_lower, normalize_directory_key,
    parent_directory_of,
};

/// Default maximum children returned by one directory listing.
const DEFAULT_DIRECTORY_LIST_LIMIT: usize = 500;

impl MemoryIndex {
    /// Compute a full [`DirectoryRollup`] in a single pass over all live entries.
    #[must_use]
    pub fn compute_directory_rollup(&self, volume_id: Option<i64>) -> DirectoryRollup {
        let mut directories: HashMap<String, DirectoryRollupStats> = HashMap::new();

        for volume in self.volumes.values() {
            let Some(vid) = volume.id else {
                continue;
            };
            if volume_id.is_some() && volume_id != Some(vid) {
                continue;
            }
            let key = normalize_directory_key(&volume.mount_point);
            directories.entry(key).or_insert_with(|| DirectoryRollupStats {
                display_path: volume.mount_point.clone(),
                volume_id: vid,
                ..DirectoryRollupStats::default()
            });
        }

        for entry in &self.entries {
            if !entry.alive {
                continue;
            }
            if volume_id.is_some() && volume_id != Some(entry.volume_id) {
                continue;
            }

            let full_path = self.full_path_str(entry);
            if entry.is_directory {
                let dir_key = normalize_directory_key(full_path);
                let stats = directories.entry(dir_key).or_insert_with(|| DirectoryRollupStats {
                    display_path: full_path.to_string(),
                    volume_id: entry.volume_id,
                    ..DirectoryRollupStats::default()
                });
                if stats.display_path.is_empty() {
                    stats.display_path = full_path.to_string();
                }

                let mut ancestor = parent_directory_of(full_path);
                while let Some(parent_path) = ancestor {
                    let parent_key = normalize_directory_key(&parent_path);
                    let parent_stats = directories.entry(parent_key).or_insert_with(|| DirectoryRollupStats {
                        display_path: parent_path.clone(),
                        volume_id: entry.volume_id,
                        ..DirectoryRollupStats::default()
                    });
                    parent_stats.directory_count += 1;
                    ancestor = parent_directory_of(&parent_path);
                }
            } else {
                let mut ancestor = parent_directory_of(full_path);
                let mut is_immediate_parent = true;
                while let Some(parent_path) = ancestor {
                    let parent_key = normalize_directory_key(&parent_path);
                    let parent_stats = directories.entry(parent_key).or_insert_with(|| DirectoryRollupStats {
                        display_path: parent_path.clone(),
                        volume_id: entry.volume_id,
                        ..DirectoryRollupStats::default()
                    });
                    parent_stats.recursive_bytes = parent_stats.recursive_bytes.saturating_add(entry.size);
                    parent_stats.file_count += 1;
                    if is_immediate_parent {
                        parent_stats.direct_bytes = parent_stats.direct_bytes.saturating_add(entry.size);
                        is_immediate_parent = false;
                    }
                    ancestor = parent_directory_of(&parent_path);
                }
            }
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
            let Some(parent) = parent_directory_of(full_path) else {
                continue;
            };
            if normalize_directory_key(&parent) != target_key {
                continue;
            }

            if entry.is_directory {
                let child_key = normalize_directory_key(full_path);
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

        let mut seen_mount_keys: HashSet<String> = HashSet::new();
        for volume in self.get_all_volumes() {
            let Some(vid) = volume.id else {
                continue;
            };
            if query.volume_id.is_some() && query.volume_id != Some(vid) {
                continue;
            }
            let key = normalize_directory_key(&volume.mount_point);
            seen_mount_keys.insert(key.clone());
            let stats = rollup.directories.get(&key);
            let vol_bytes = stats.map_or(0, |item| item.recursive_bytes);
            let vol_direct = stats.map_or(0, |item| item.direct_bytes);
            let vol_files = stats.map_or(0, |item| item.file_count);
            let vol_dirs = stats.map_or(0, |item| item.directory_count);

            total_bytes = total_bytes.saturating_add(vol_bytes);
            total_files = total_files.saturating_add(vol_files);
            total_directories = total_directories.saturating_add(vol_dirs);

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
        let Some(parent) = parent_directory_of(&stats.display_path) else {
            continue;
        };
        if normalize_directory_key(&parent) != target_key {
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

/// Sort [`DirectoryNode`] items according to `sort_by` and `sort_dir`.
fn sort_directory_nodes(nodes: &mut [DirectoryNode], sort_by: WebSortField, sort_dir: WebSortDirection) {
    nodes.sort_by(|left, right| {
        let ordering = match sort_by {
            WebSortField::Name => left
                .name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.full_path.cmp(&right.full_path)),
            WebSortField::Size => left
                .size
                .cmp(&right.size)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
            WebSortField::Modified => left
                .modified_unix
                .cmp(&right.modified_unix)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
            WebSortField::Path => left.full_path.to_lowercase().cmp(&right.full_path.to_lowercase()),
            WebSortField::Extension => extract_extension_lower(&left.name)
                .cmp(&extract_extension_lower(&right.name))
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase())),
        };
        match sort_dir {
            WebSortDirection::Asc => ordering,
            WebSortDirection::Desc => ordering.reverse(),
        }
    });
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
}

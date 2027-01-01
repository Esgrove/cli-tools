//! Scanned file and hash cache operations for `vconvert` on the unified `cli-tools.redb`.
//!
//! Stores ffprobe results in the shared `scanned_files` and `file_hashes` `redb` tables
//! so later scans and sibling media tools (`dupefind`, `vstats`, `vres`, `thumbs`)
//! reuse cached metadata without re-running ffprobe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_common::unix_now_seconds;
use cli_tools_db::store;
use cli_tools_media::scan_cache::{
    FILE_HASHES_TABLE, PENDING_FILES_TABLE, SCANNED_FILES_TABLE, ScannedFileRecord, is_definitively_missing,
};
use rayon::prelude::*;
use redb::ReadableTable;

use super::{Database, file_modified_time_ns};
use crate::types::VideoInfo;

impl Database {
    /// Insert or update a single scanned file cache entry.
    ///
    /// Width and height are the displayed size, so the coded size is recorded as unknown
    /// and the rotation as none, which readers turn back into the same displayed size.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn upsert_scanned_file(&self, path: &Path, info: &VideoInfo) -> Result<()> {
        let Some(path_str) = path.to_str() else {
            return Ok(());
        };
        let now = unix_now_seconds();
        let modified_time_ns = file_modified_time_ns(path);
        let record = scanned_record_from_video_info(info, now, modified_time_ns);

        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin scanned file write transaction")?;
        {
            let mut table = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            table
                .insert(path_str, &record)
                .context("Failed to upsert scanned file")?;
        }
        write_txn
            .commit()
            .context("Failed to commit scanned file write transaction")?;
        Ok(())
    }

    /// Insert or update multiple scanned file cache entries in a single write transaction.
    ///
    /// All filesystem `stat()` calls run before taking the write transaction.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started or committed.
    pub fn batch_upsert_scanned_files(&mut self, entries: &[(&Path, &VideoInfo)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let prepared: Vec<(&str, &VideoInfo, i64)> = entries
            .iter()
            .filter_map(|&(path, info)| {
                let path_str = path.to_str()?;
                let modified_time_ns = file_modified_time_ns(path);
                Some((path_str, info, modified_time_ns))
            })
            .collect();

        if prepared.is_empty() {
            return Ok(0);
        }

        let now = unix_now_seconds();
        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin scanned files batch transaction")?;
        let mut count = 0;

        {
            let mut table = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            for (path_str, info, modified_time_ns) in prepared {
                let record = scanned_record_from_video_info(info, now, modified_time_ns);
                table
                    .insert(path_str, &record)
                    .context("Failed to upsert scanned file")?;
                count += 1;
            }
        }

        write_txn
            .commit()
            .context("Failed to commit scanned files batch transaction")?;
        Ok(count)
    }

    /// Update cached path keys in `scanned_files`, `file_hashes`, and `pending_files` after a rename.
    ///
    /// # Errors
    /// Returns an error if the update transaction fails.
    pub fn move_cached_path(&mut self, old_path: &Path, new_path: &Path) -> Result<()> {
        let (Some(old_str), Some(new_str)) = (old_path.to_str(), new_path.to_str()) else {
            return Ok(());
        };
        if old_str == new_str {
            return Ok(());
        }

        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin move_cached_path transaction")?;
        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let _ = scanned
                .remove(new_str)
                .context("Failed to clear target scanned entry")?;
            let moved_scanned = scanned
                .remove(old_str)
                .context("Failed to remove source scanned entry")?
                .map(|guard| guard.value());
            if let Some(record) = moved_scanned {
                scanned
                    .insert(new_str, &record)
                    .context("Failed to insert moved scanned entry")?;
            }

            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            let _ = hashes.remove(new_str).context("Failed to clear target hash entry")?;
            let moved_hash = hashes
                .remove(old_str)
                .context("Failed to remove source hash entry")?
                .map(|guard| guard.value());
            if let Some(record) = moved_hash {
                hashes
                    .insert(new_str, &record)
                    .context("Failed to insert moved hash entry")?;
            }

            let mut pending = write_txn
                .open_table(PENDING_FILES_TABLE)
                .context("Failed to open pending_files table")?;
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
        write_txn
            .commit()
            .context("Failed to commit move_cached_path transaction")?;
        Ok(())
    }

    /// Remove cached scan and hash rows for a deleted or replaced file path.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn remove_cached_path(&self, path: &Path) -> Result<()> {
        let Some(path_str) = path.to_str() else {
            return Ok(());
        };
        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin remove_cached_path transaction")?;
        {
            let mut scanned = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            let _ = scanned.remove(path_str).context("Failed to remove scanned file")?;

            let mut hashes = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            let _ = hashes.remove(path_str).context("Failed to remove file hash")?;
        }
        write_txn
            .commit()
            .context("Failed to commit remove_cached_path transaction")?;
        Ok(())
    }

    /// Look up a previously scanned file by path and size.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    #[cfg(test)]
    pub fn find_scanned_file(&self, path: &Path, size_bytes: u64) -> Result<Option<VideoInfo>> {
        let Some(path_str) = path.to_str() else {
            return Ok(None);
        };
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(None);
        };
        let Some(guard) = table.get(path_str).context("Failed to query scanned file")? else {
            return Ok(None);
        };
        let record = guard.value();
        if record.size_bytes != size_bytes {
            return Ok(None);
        }
        Ok(Some(video_info_from_scanned_record(&record)))
    }

    /// Load all scanned file cache entries into a `HashMap` keyed by full path.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn get_all_scanned_files(&self) -> Result<HashMap<String, VideoInfo>> {
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(HashMap::new());
        };

        let mut entries = HashMap::new();
        for entry in table.iter().context("Failed to iterate scanned_files")? {
            let (key, value) = entry.context("Failed to read scanned_files entry")?;
            let record = value.value();
            entries.insert(key.value().to_owned(), video_info_from_scanned_record(&record));
        }
        Ok(entries)
    }

    /// Load all scanned file cache entries alongside their recorded nanosecond modification times.
    ///
    /// # Errors
    /// Returns an error if the database query fails.
    pub(crate) fn get_all_scanned_files_with_mtime(&self) -> Result<HashMap<String, (VideoInfo, i64)>> {
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(HashMap::new());
        };

        let mut entries = HashMap::new();
        for entry in table.iter().context("Failed to iterate scanned_files")? {
            let (key, value) = entry.context("Failed to read scanned_files entry")?;
            let record = value.value();
            let modified_time_ns = record.modified_time_ns;
            entries.insert(
                key.value().to_owned(),
                (video_info_from_scanned_record(&record), modified_time_ns),
            );
        }
        Ok(entries)
    }

    /// Remove scanned cache entries for files confirmed missing on mounted volumes.
    ///
    /// Groups paths by drive root so checks run in parallel via Rayon without holding a write lock,
    /// and skips paths on unmounted/offline volumes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn remove_missing_scanned_files(&mut self) -> Result<usize> {
        let all_paths = self.collect_table_paths(SCANNED_FILES_TABLE)?;
        let missing_paths = find_missing_paths(&all_paths);
        if missing_paths.is_empty() {
            return Ok(0);
        }

        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin remove_missing_scanned_files transaction")?;
        let mut removed = 0usize;
        {
            let mut table = write_txn
                .open_table(SCANNED_FILES_TABLE)
                .context("Failed to open scanned_files table")?;
            for path in &missing_paths {
                if let Some(path_str) = path.to_str()
                    && table
                        .remove(path_str)
                        .context("Failed to remove missing scanned file")?
                        .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn
            .commit()
            .context("Failed to commit remove_missing_scanned_files transaction")?;
        Ok(removed)
    }

    /// Remove `file_hashes` entries for files confirmed missing on mounted volumes.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn remove_missing_file_hashes(&mut self) -> Result<usize> {
        let all_paths = self.collect_table_paths(FILE_HASHES_TABLE)?;
        let missing_paths = find_missing_paths(&all_paths);
        if missing_paths.is_empty() {
            return Ok(0);
        }

        let write_txn = self
            .database
            .writable()?
            .begin_write()
            .context("Failed to begin remove_missing_file_hashes transaction")?;
        let mut removed = 0usize;
        {
            let mut table = write_txn
                .open_table(FILE_HASHES_TABLE)
                .context("Failed to open file_hashes table")?;
            for path in &missing_paths {
                if let Some(path_str) = path.to_str()
                    && table
                        .remove(path_str)
                        .context("Failed to remove missing file hash")?
                        .is_some()
                {
                    removed += 1;
                }
            }
        }
        write_txn
            .commit()
            .context("Failed to commit remove_missing_file_hashes transaction")?;
        Ok(removed)
    }

    /// Return the total number of entries in the scanned files cache.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn scanned_file_count(&self) -> Result<u64> {
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, SCANNED_FILES_TABLE)? else {
            return Ok(0);
        };
        Ok(table.iter().context("Failed to iterate scanned_files")?.count() as u64)
    }

    /// Return the total number of entries in the shared file hashes cache.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn file_hash_count(&self) -> Result<u64> {
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, FILE_HASHES_TABLE)? else {
            return Ok(0);
        };
        Ok(table.iter().context("Failed to iterate file_hashes")?.count() as u64)
    }

    /// Collect all path keys from a string-keyed `redb` table.
    fn collect_table_paths<V: redb::Value + 'static>(
        &self,
        definition: redb::TableDefinition<'_, &str, V>,
    ) -> Result<Vec<PathBuf>> {
        let read_txn = self.database.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, definition)? else {
            return Ok(Vec::new());
        };
        let mut paths = Vec::new();
        for entry in table.iter().context("Failed to iterate cache table keys")? {
            let (key, _) = entry.context("Failed to read cache table key")?;
            paths.push(PathBuf::from(key.value()));
        }
        Ok(paths)
    }
}

/// Convert `vconvert`'s [`VideoInfo`] into a shared [`ScannedFileRecord`].
fn scanned_record_from_video_info(info: &VideoInfo, scanned_time: i64, modified_time_ns: i64) -> ScannedFileRecord {
    ScannedFileRecord {
        size_bytes: info.size_bytes,
        codec: info.codec.clone(),
        bitrate_kbps: info.bitrate_kbps,
        duration: info.duration,
        width: info.width,
        height: info.height,
        coded_width: 0,
        coded_height: 0,
        rotation: 0,
        frames_per_second: info.frames_per_second,
        bit_depth: info.bit_depth,
        scanned_time,
        modified_time_ns,
    }
}

/// Convert a shared [`ScannedFileRecord`] into `vconvert`'s [`VideoInfo`].
fn video_info_from_scanned_record(record: &ScannedFileRecord) -> VideoInfo {
    VideoInfo {
        codec: record.codec.clone(),
        bitrate_kbps: record.bitrate_kbps,
        size_bytes: record.size_bytes,
        duration: record.duration,
        width: record.width,
        height: record.height,
        frames_per_second: record.frames_per_second,
        bit_depth: record.bit_depth,
        warning: None,
    }
}

/// Filter `all_paths` in parallel per drive root to those confirmed missing on mounted volumes.
fn find_missing_paths(all_paths: &[PathBuf]) -> Vec<PathBuf> {
    if all_paths.is_empty() {
        return Vec::new();
    }
    let drive_groups = group_paths_by_drive(all_paths);
    drive_groups
        .into_par_iter()
        .flat_map(|(_drive, paths)| {
            paths
                .into_iter()
                .filter(|path| is_definitively_missing(path))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Extract a drive or mount-point key from a path for grouping.
fn drive_key(path: &Path) -> String {
    let path_str = path.to_string_lossy();

    if let Some(without_prefix) = path_str.strip_prefix(r"\\") {
        let mut parts = without_prefix.splitn(3, '\\');
        return match (parts.next(), parts.next()) {
            (Some(server), Some(share)) => format!(r"\\{server}\{share}"),
            _ => r"\\".to_string(),
        };
    }

    if let Some(drive) = path_str.get(..2).filter(|drive| drive.ends_with(':')) {
        return drive.to_uppercase();
    }

    "/".to_string()
}

/// Group a slice of paths by their drive or mount-point key.
fn group_paths_by_drive(paths: &[PathBuf]) -> Vec<(String, Vec<PathBuf>)> {
    let mut groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for path in paths {
        let key = drive_key(path);
        groups.entry(key).or_default().push(path.clone());
    }
    groups.into_iter().collect()
}

#[cfg(test)]
mod test_drive_key {
    use super::*;

    #[test]
    fn windows_drive_letter() {
        let path = PathBuf::from(r"C:\Users\video.mkv");
        assert_eq!(drive_key(&path), "C:");
    }

    #[test]
    fn windows_drive_letter_lowercase() {
        let path = PathBuf::from(r"d:\media\video.mkv");
        assert_eq!(drive_key(&path), "D:");
    }

    #[test]
    fn windows_unc_path() {
        let path = PathBuf::from(r"\\server\share\folder\file.mkv");
        assert_eq!(drive_key(&path), r"\\server\share");
    }

    #[test]
    fn windows_unc_path_server_only() {
        let path = PathBuf::from(r"\\server");
        assert_eq!(drive_key(&path), r"\\");
    }

    #[test]
    fn unix_path() {
        let path = PathBuf::from("/home/user/video.mkv");
        assert_eq!(drive_key(&path), "/");
    }

    #[test]
    fn relative_path() {
        let path = PathBuf::from("videos/file.mkv");
        assert_eq!(drive_key(&path), "/");
    }
}

#[cfg(test)]
mod test_group_paths_by_drive {
    use super::*;

    #[test]
    fn groups_single_drive() {
        let paths = vec![PathBuf::from(r"C:\a.mkv"), PathBuf::from(r"C:\b.mkv")];
        let groups = group_paths_by_drive(&paths);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), 2);
    }

    #[test]
    fn groups_multiple_drives() {
        let paths = vec![
            PathBuf::from(r"C:\a.mkv"),
            PathBuf::from(r"D:\b.mkv"),
            PathBuf::from(r"C:\c.mkv"),
            PathBuf::from(r"D:\d.mkv"),
            PathBuf::from(r"E:\e.mkv"),
        ];
        let groups = group_paths_by_drive(&paths);
        assert_eq!(groups.len(), 3);

        let groups_map: HashMap<String, Vec<PathBuf>> = groups.into_iter().collect();
        assert_eq!(groups_map.get("C:").expect("Expected C: group").len(), 2);
        assert_eq!(groups_map.get("D:").expect("Expected D: group").len(), 2);
        assert_eq!(groups_map.get("E:").expect("Expected E: group").len(), 1);
    }

    #[test]
    fn groups_empty_input() {
        let paths: Vec<PathBuf> = vec![];
        let groups = group_paths_by_drive(&paths);
        assert_eq!(groups, [] as [(String, Vec<PathBuf>); 0]);
    }

    #[test]
    fn groups_unix_paths_into_single_group() {
        let paths = vec![
            PathBuf::from("/home/user/a.mkv"),
            PathBuf::from("/mnt/data/b.mkv"),
            PathBuf::from("/tmp/c.mkv"),
        ];
        let groups = group_paths_by_drive(&paths);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "/");
        assert_eq!(groups[0].1.len(), 3);
    }

    #[test]
    fn groups_mixed_unc_and_drive_paths() {
        let paths = vec![
            PathBuf::from(r"C:\local.mkv"),
            PathBuf::from(r"\\server\share\remote.mkv"),
            PathBuf::from(r"C:\other.mkv"),
        ];
        let groups = group_paths_by_drive(&paths);
        assert_eq!(groups.len(), 2);

        let groups_map: HashMap<String, Vec<PathBuf>> = groups.into_iter().collect();
        assert_eq!(groups_map.get("C:").expect("Expected C: group").len(), 2);
        assert_eq!(groups_map.get(r"\\server\share").expect("Expected UNC group").len(), 1);
    }
}

#[cfg(test)]
mod test_scanned_files_mutation_gaps {
    use cli_tools_media::scan_cache::FileHashRecord;

    use super::*;

    #[test]
    fn cache_move_remove_and_file_hash_cleanup_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cache.redb");
        let mut db = Database::open_at(&db_path).unwrap();

        let existing = dir.path().join("keep.mp4");
        let moved_dest = dir.path().join("moved.mp4");
        std::fs::write(&existing, "data").unwrap();

        let info = VideoInfo {
            codec: "hevc".to_string(),
            bitrate_kbps: 5_000,
            duration: 60.0,
            width: 1920,
            height: 1080,
            frames_per_second: 24.0,
            bit_depth: 8,
            size_bytes: 4,
            warning: None,
        };
        db.upsert_scanned_file(&existing, &info).unwrap();
        db.move_cached_path(&existing, &moved_dest).unwrap();
        let after_move = db.get_all_scanned_files().unwrap();
        assert!(!after_move.contains_key(&existing.to_string_lossy().into_owned()));
        assert!(after_move.contains_key(&moved_dest.to_string_lossy().into_owned()));

        db.remove_cached_path(&moved_dest).unwrap();
        let after_remove = db.get_all_scanned_files().unwrap();
        assert!(!after_remove.contains_key(&moved_dest.to_string_lossy().into_owned()));

        // Seed file_hashes directly and verify file_hash_count and remove_missing_file_hashes.
        assert_eq!(db.file_hash_count().unwrap(), 0);
        let missing_one = dir.path().join("gone1.mp4");
        let missing_two = dir.path().join("gone2.mp4");
        {
            let write_txn = db.database.writable().unwrap().begin_write().unwrap();
            {
                let mut hashes = write_txn.open_table(FILE_HASHES_TABLE).unwrap();
                for path in [&existing, &missing_one, &missing_two] {
                    hashes
                        .insert(
                            path.to_str().unwrap(),
                            &FileHashRecord {
                                size_bytes: 4,
                                modified_time_ns: 1,
                                blake3_hash: "deadbeef".to_string(),
                                hashed_time: 1,
                            },
                        )
                        .unwrap();
                }
            }
            write_txn.commit().unwrap();
        }
        assert_eq!(db.file_hash_count().unwrap(), 3);
        assert_eq!(db.remove_missing_file_hashes().unwrap(), 2);
        assert_eq!(db.file_hash_count().unwrap(), 1);
    }
}

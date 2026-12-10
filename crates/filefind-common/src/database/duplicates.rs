//! Duplicate detection that groups indexed files by their case-insensitive file stem.
//!
//! The scan reads non-directory entries once in `full_path` order,
//! counts stems in a first pass, and collects every stem occurring more than once.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
use redb::{ReadableDatabase, ReadableTable};

use super::Database;
use super::schema::{FILES_TABLE, StoredFile};
use crate::types::FileEntry;

/// Number of processed files between duplicate scan progress updates.
const DUPLICATE_PROGRESS_UPDATE_INTERVAL: u64 = 1_000;

impl Database {
    /// Find all duplicate files grouped by case-insensitive file stem.
    ///
    /// The stem is the name without extension.
    /// Returns groups of files that share the same stem.
    /// Groups are ordered alphabetically by stem.
    /// Only non-directory entries are considered.
    /// Only groups with 2 or more files are returned.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn find_duplicates(&self) -> Result<Vec<(String, Vec<FileEntry>)>> {
        self.find_duplicates_with_progress(|_, _| {})
    }

    /// Find duplicate files and report scan progress.
    ///
    /// The progress callback receives `(processed, total)` counts.
    /// Duplicate detection counts stems in a first pass and collects matching groups in a second pass.
    /// Therefore, `total` is twice the number of indexed non-directory files.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn find_duplicates_with_progress<F>(&self, mut update_progress: F) -> Result<Vec<(String, Vec<FileEntry>)>>
    where
        F: FnMut(u64, u64),
    {
        let files = self.read_non_directory_files()?;
        let total_files = u64::try_from(files.len()).unwrap_or(u64::MAX);
        let total_work = total_files.saturating_mul(2);
        update_progress(0, total_work);

        if files.is_empty() {
            return Ok(Vec::new());
        }

        let duplicate_stems = find_duplicate_stems(&files, total_work, &mut update_progress);

        if duplicate_stems.is_empty() {
            update_progress(total_work, total_work);
            return Ok(Vec::new());
        }

        let groups = collect_duplicate_groups(files, &duplicate_stems, total_files, total_work, &mut update_progress);
        update_progress(total_work, total_work);

        Ok(groups.into_iter().collect())
    }

    /// Read all non-directory rows once in ascending `full_path` order.
    fn read_non_directory_files(&self) -> Result<Vec<(String, StoredFile)>> {
        let read_transaction = self
            .database
            .begin_read()
            .context("Failed to begin duplicate scan read")?;
        let files_table = read_transaction
            .open_table(FILES_TABLE)
            .context("Failed to open files table for duplicate scan")?;

        let mut files = Vec::new();
        for row in files_table.iter()? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if !stored.is_directory {
                files.push((path_guard.value().to_string(), stored));
            }
        }
        Ok(files)
    }
}

/// Return the filename stem using filefind's duplicate matching rules.
///
/// The stem is the portion before the final dot.
/// Dotfiles such as `.gitignore` keep their full name as the stem.
#[must_use]
pub fn file_stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

/// Replace the contents of `buffer` with `text` lowercased.
///
/// ASCII text is lowercased in place in the reused buffer.
/// Other text goes through `str::to_lowercase`, which also handles a final sigma.
pub fn lowercase_into(text: &str, buffer: &mut String) {
    buffer.clear();
    if text.is_ascii() {
        buffer.push_str(text);
        buffer.make_ascii_lowercase();
    } else {
        buffer.push_str(&text.to_lowercase());
    }
}

/// Count stems across `files` and return the lowercased stems that occur more than once.
fn find_duplicate_stems<F>(files: &[(String, StoredFile)], total_work: u64, update_progress: &mut F) -> HashSet<String>
where
    F: FnMut(u64, u64),
{
    let mut stem_counts: HashMap<String, u64> = HashMap::new();
    let mut processed = 0_u64;
    let mut stem = String::new();

    for (_, stored) in files {
        lowercase_into(file_stem(&stored.name), &mut stem);
        if let Some(count) = stem_counts.get_mut(stem.as_str()) {
            *count += 1;
        } else {
            stem_counts.insert(stem.clone(), 1);
        }
        processed += 1;
        report_duplicate_progress(processed, total_work, update_progress);
    }
    update_progress(processed, total_work);

    stem_counts
        .into_iter()
        .filter_map(|(stem, count)| (count >= 2).then_some(stem))
        .collect()
}

/// Collect entries whose stems belong to `duplicate_stems`, preserving ascending `full_path` order.
fn collect_duplicate_groups<F>(
    files: Vec<(String, StoredFile)>,
    duplicate_stems: &HashSet<String>,
    total_files: u64,
    total_work: u64,
    update_progress: &mut F,
) -> BTreeMap<String, Vec<FileEntry>>
where
    F: FnMut(u64, u64),
{
    let mut groups: BTreeMap<String, Vec<FileEntry>> = BTreeMap::new();
    let mut processed = total_files;
    let mut stem = String::new();

    for (full_path, stored) in files {
        lowercase_into(file_stem(&stored.name), &mut stem);
        if duplicate_stems.contains(stem.as_str()) {
            let entry = stored.into_entry(full_path);
            if let Some(group) = groups.get_mut(stem.as_str()) {
                group.push(entry);
            } else {
                groups.insert(stem.clone(), vec![entry]);
            }
        }
        processed += 1;
        report_duplicate_progress(processed, total_work, update_progress);
    }

    groups
}

/// Report duplicate scan progress at throttled intervals.
///
/// Always reports the final update.
/// Intermediate updates are limited to avoid excessive terminal redraws.
fn report_duplicate_progress<F>(processed: u64, total: u64, update_progress: &mut F)
where
    F: FnMut(u64, u64),
{
    if processed == total || processed.is_multiple_of(DUPLICATE_PROGRESS_UPDATE_INTERVAL) {
        update_progress(processed, total);
    }
}

#[cfg(test)]
mod test_file_stem {
    use super::*;

    #[test]
    fn test_file_stem() {
        assert_eq!(file_stem("report.pdf"), "report");
        assert_eq!(file_stem("archive.tar.gz"), "archive.tar");
        assert_eq!(file_stem("Makefile"), "Makefile");
        assert_eq!(file_stem(".gitignore"), ".gitignore");
        assert_eq!(file_stem("trailing."), "trailing");
        assert_eq!(file_stem("."), ".");
        assert_eq!(file_stem(""), "");
    }

    #[test]
    fn test_file_stem_multibyte_characters() {
        assert_eq!(file_stem("äöü.txt"), "äöü");
        assert_eq!(file_stem("日本語.文書"), "日本語");
        assert_eq!(file_stem("😀.😀.png"), "😀.😀");
    }
}

#[cfg(test)]
mod test_duplicate_progress_reporting {
    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    #[test]
    fn report_duplicate_progress_fires_at_interval_and_completion() {
        let mut updates = Vec::new();
        report_duplicate_progress(1, 10, &mut |done, total| updates.push((done, total)));
        assert_eq!(updates, Vec::new());

        report_duplicate_progress(DUPLICATE_PROGRESS_UPDATE_INTERVAL, 500_000, &mut |done, total| {
            updates.push((done, total));
        });
        assert_eq!(updates, vec![(DUPLICATE_PROGRESS_UPDATE_INTERVAL, 500_000)]);

        report_duplicate_progress(10, 10, &mut |done, total| updates.push((done, total)));
        assert_eq!(updates, vec![(DUPLICATE_PROGRESS_UPDATE_INTERVAL, 500_000), (10, 10)]);
    }

    #[test]
    fn find_duplicates_with_progress_reports_stem_and_collection_completion() {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "vol".to_string(),
                "/data".to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for (name, full_path) in [
            ("clip.mp4", "/data/a/clip.mp4"),
            ("clip.mkv", "/data/b/clip.mkv"),
            ("unique.txt", "/data/unique.txt"),
        ] {
            database
                .insert_file(&FileEntry::new(
                    volume_id,
                    name.to_string(),
                    full_path.to_string(),
                    false,
                ))
                .unwrap();
        }

        let mut progress = Vec::new();
        let groups = database
            .find_duplicates_with_progress(|done, total| progress.push((done, total)))
            .unwrap();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "clip");
        assert_eq!(groups[0].1.len(), 2);
        // Three files -> total_work = 6; stem phase finishes at (3, 6) and collection at (6, 6).
        assert!(progress.contains(&(3, 6)), "progress was {progress:?}");
        assert_eq!(progress.last().copied(), Some((6, 6)));

        // Direct call to `collect_duplicate_groups` must advance `processed` to `total_work`.
        let entries = vec![
            (
                "/data/a/clip.mp4".to_string(),
                StoredFile::from_entry(
                    1,
                    &FileEntry::new(volume_id, "clip.mp4".to_string(), "/data/a/clip.mp4".to_string(), false),
                ),
            ),
            (
                "/data/b/clip.mkv".to_string(),
                StoredFile::from_entry(
                    2,
                    &FileEntry::new(volume_id, "clip.mkv".to_string(), "/data/b/clip.mkv".to_string(), false),
                ),
            ),
            (
                "/data/unique.txt".to_string(),
                StoredFile::from_entry(
                    3,
                    &FileEntry::new(
                        volume_id,
                        "unique.txt".to_string(),
                        "/data/unique.txt".to_string(),
                        false,
                    ),
                ),
            ),
        ];
        let duplicate_stems = HashSet::from(["clip".to_string()]);
        let mut direct_progress = Vec::new();
        let direct_groups = collect_duplicate_groups(entries, &duplicate_stems, 3, 6, &mut |done, total| {
            direct_progress.push((done, total));
        });
        assert_eq!(direct_groups.len(), 1);
        assert_eq!(direct_progress, vec![(6, 6)]);
    }
}

//! Duplicate detection that groups indexed files by their case-insensitive file stem.
//!
//! The scan counts stems in one pass over the file names,
//! then collects the entries of every stem that occurs more than once.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};

use super::{Database, row_to_file_entry};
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
    /// Duplicate detection scans file names once to count stems.
    /// It then scans file entries once to collect matching groups.
    /// Therefore, `total` is twice the number of indexed non-directory files.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn find_duplicates_with_progress<F>(&self, mut update_progress: F) -> Result<Vec<(String, Vec<FileEntry>)>>
    where
        F: FnMut(u64, u64),
    {
        let total_files_count = self
            .connection
            .query_row("SELECT COUNT(*) FROM files WHERE is_directory = 0", [], |row| {
                row.get::<_, i64>(0)
            })
            .context("Failed to count files for duplicate scan")?;
        let total_files = u64::try_from(total_files_count).context("File count was negative")?;
        let total_work = total_files.saturating_mul(2);
        update_progress(0, total_work);

        if total_files == 0 {
            return Ok(Vec::new());
        }

        let duplicate_stems = self.find_duplicate_stems(total_work, &mut update_progress)?;

        if duplicate_stems.is_empty() {
            update_progress(total_work, total_work);
            return Ok(Vec::new());
        }

        let groups = self.collect_duplicate_groups(&duplicate_stems, total_files, total_work, &mut update_progress)?;
        update_progress(total_work, total_work);

        Ok(groups.into_iter().collect())
    }

    /// Scan indexed file names and return stems that appear more than once.
    ///
    /// Reports progress while reading each file name.
    /// The returned stems are lowercased for case-insensitive grouping.
    fn find_duplicate_stems<F>(&self, total_work: u64, update_progress: &mut F) -> Result<HashSet<String>>
    where
        F: FnMut(u64, u64),
    {
        let mut stem_counts: HashMap<String, u64> = HashMap::new();
        let mut file_statement = self.connection.prepare(
            r"
            SELECT name
            FROM files
            WHERE is_directory = 0
            ",
        )?;
        let mut rows = file_statement.query([])?;
        let mut processed = 0;
        let mut stem = String::new();

        while let Some(row) = rows.next()? {
            lowercase_into(file_stem(row.get_ref(0)?.as_str()?), &mut stem);
            if let Some(count) = stem_counts.get_mut(stem.as_str()) {
                *count += 1;
            } else {
                stem_counts.insert(stem.clone(), 1);
            }
            processed += 1;
            report_duplicate_progress(processed, total_work, update_progress);
        }
        update_progress(processed, total_work);

        Ok(stem_counts
            .into_iter()
            .filter_map(|(stem, count)| (count >= 2).then_some(stem))
            .collect())
    }

    /// Collect file entries whose stems are known duplicates.
    ///
    /// Groups are keyed by lowercased stem.
    /// Files are read ordered by full path.
    /// This preserves path order within each duplicate group.
    /// Progress starts at `total_files` because stem counting is the first half of the scan.
    fn collect_duplicate_groups<F>(
        &self,
        duplicate_stems: &HashSet<String>,
        total_files: u64,
        total_work: u64,
        update_progress: &mut F,
    ) -> Result<BTreeMap<String, Vec<FileEntry>>>
    where
        F: FnMut(u64, u64),
    {
        let mut file_statement = self.connection.prepare(
            r"
            SELECT id, volume_id, parent_id, name, full_path, is_directory, size, created_time, modified_time, mft_reference
            FROM files
            WHERE is_directory = 0
            ORDER BY full_path
            ",
        )?;
        let mut rows = file_statement.query([])?;
        let mut groups: BTreeMap<String, Vec<FileEntry>> = BTreeMap::new();
        let mut processed = total_files;
        let mut stem = String::new();

        while let Some(row) = rows.next()? {
            // Only rows with a duplicate stem are read into a full entry
            lowercase_into(file_stem(row.get_ref(3)?.as_str()?), &mut stem);
            if duplicate_stems.contains(stem.as_str()) {
                let entry = row_to_file_entry(row)?;
                if let Some(group) = groups.get_mut(stem.as_str()) {
                    group.push(entry);
                } else {
                    groups.insert(stem.clone(), vec![entry]);
                }
            }
            processed += 1;
            report_duplicate_progress(processed, total_work, update_progress);
        }

        Ok(groups)
    }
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

/// Return the filename stem using filefind's duplicate matching rules.
///
/// The stem is the portion before the final dot.
/// Dotfiles such as `.gitignore` keep their full name as the stem.
fn file_stem(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

/// Replace the contents of `buffer` with `text` lowercased.
///
/// ASCII text is lowercased in place in the reused buffer.
/// Other text goes through `str::to_lowercase`, which also handles a final sigma.
fn lowercase_into(text: &str, buffer: &mut String) {
    buffer.clear();
    if text.is_ascii() {
        buffer.push_str(text);
        buffer.make_ascii_lowercase();
    } else {
        buffer.push_str(&text.to_lowercase());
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
    }
}

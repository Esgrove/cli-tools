//! Duplicate detection that groups indexed files by a key chosen with `DuplicateOptions`.
//!
//! The key is the case-insensitive file stem by default,
//! the stem without resolution and codec tags with `DuplicateMatch::Normalized`,
//! or the file size with `DuplicateMatch::Size`.
//! The scan reads non-directory entries once in `full_path` order,
//! counts keys in a first pass, and collects every key occurring more than once.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use anyhow::{Context, Result};
#[cfg(feature = "clap")]
use clap::ValueEnum;
use cli_tools_common::normalize_stem;
use redb::{ReadableDatabase, ReadableTable};
use serde::{Deserialize, Serialize};

use super::Database;
use super::schema::{FILES_TABLE, StoredFile};
use crate::types::FileEntry;

/// Number of processed files between duplicate scan progress updates.
const DUPLICATE_PROGRESS_UPDATE_INTERVAL: u64 = 1_000;

/// Number of digits a size key is padded to, so that size keys sort in numeric order.
const SIZE_KEY_WIDTH: usize = 20;

/// Which files a duplicate search considers the same.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateOptions {
    /// The key files are grouped by.
    pub match_mode: DuplicateMatch,
    /// Files smaller than this many bytes are left out.
    pub min_size: u64,
}

/// The key that duplicate files share.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum DuplicateMatch {
    /// The lowercase file stem, the name without its extension.
    #[default]
    Stem,
    /// The lowercase file stem without resolution and codec tags, as dupefind matches names.
    Normalized,
    /// The file size. Empty files are left out.
    Size,
}

impl DuplicateOptions {
    /// Options that group files by `match_mode` and keep files of every size.
    #[must_use]
    pub const fn new(match_mode: DuplicateMatch) -> Self {
        Self {
            match_mode,
            min_size: 0,
        }
    }

    /// Write the duplicate key of a file with this `name` and `size` into `buffer`.
    ///
    /// Returns false, leaving `buffer` unspecified, when the file is left out of duplicate grouping.
    /// A size key is zero padded, so size keys sort in numeric order.
    pub fn write_key(&self, name: &str, size: u64, buffer: &mut String) -> bool {
        if size < self.min_size {
            return false;
        }
        match self.match_mode {
            DuplicateMatch::Stem => lowercase_into(file_stem(name), buffer),
            DuplicateMatch::Normalized => {
                buffer.clear();
                buffer.push_str(&normalize_stem(file_stem(name)));
            }
            DuplicateMatch::Size => {
                if size == 0 {
                    return false;
                }
                buffer.clear();
                // Writing to a `String` cannot fail.
                let _ = write!(buffer, "{size:0SIZE_KEY_WIDTH$}");
            }
        }
        true
    }

    /// The file size that a size mode key written by `write_key` stands for.
    #[must_use]
    pub fn size_of_key(key: &str) -> Option<u64> {
        key.parse().ok()
    }
}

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
    pub fn find_duplicates_with_progress<F>(&self, update_progress: F) -> Result<Vec<(String, Vec<FileEntry>)>>
    where
        F: FnMut(u64, u64),
    {
        self.find_duplicates_with_options(&DuplicateOptions::default(), update_progress)
    }

    /// Find duplicate files grouped by the key `options` choose, and report scan progress.
    ///
    /// Groups are ordered by key, and the files of a group by `full_path`.
    /// Size keys are zero padded, so size groups are ordered from the smallest size.
    /// The progress callback receives `(processed, total)` counts as in `find_duplicates_with_progress`.
    ///
    /// # Errors
    /// Returns an error if the database operation fails.
    pub fn find_duplicates_with_options<F>(
        &self,
        options: &DuplicateOptions,
        mut update_progress: F,
    ) -> Result<Vec<(String, Vec<FileEntry>)>>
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

        let duplicate_stems = find_duplicate_stems(&files, options, total_work, &mut update_progress);

        if duplicate_stems.is_empty() {
            update_progress(total_work, total_work);
            return Ok(Vec::new());
        }

        let groups = collect_duplicate_groups(
            files,
            options,
            &duplicate_stems,
            total_files,
            total_work,
            &mut update_progress,
        );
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

/// Count keys across `files` and return the keys that occur more than once.
fn find_duplicate_stems<F>(
    files: &[(String, StoredFile)],
    options: &DuplicateOptions,
    total_work: u64,
    update_progress: &mut F,
) -> HashSet<String>
where
    F: FnMut(u64, u64),
{
    let mut stem_counts: HashMap<String, u64> = HashMap::new();
    let mut processed = 0_u64;
    let mut stem = String::new();

    for (_, stored) in files {
        processed += 1;
        if !options.write_key(&stored.name, stored.size, &mut stem) {
            report_duplicate_progress(processed, total_work, update_progress);
            continue;
        }
        if let Some(count) = stem_counts.get_mut(stem.as_str()) {
            *count += 1;
        } else {
            stem_counts.insert(stem.clone(), 1);
        }
        report_duplicate_progress(processed, total_work, update_progress);
    }
    update_progress(processed, total_work);

    stem_counts
        .into_iter()
        .filter_map(|(stem, count)| (count >= 2).then_some(stem))
        .collect()
}

/// Collect entries whose keys belong to `duplicate_stems`, preserving ascending `full_path` order.
fn collect_duplicate_groups<F>(
    files: Vec<(String, StoredFile)>,
    options: &DuplicateOptions,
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
        if options.write_key(&stored.name, stored.size, &mut stem) && duplicate_stems.contains(stem.as_str()) {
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
        let direct_groups = collect_duplicate_groups(
            entries,
            &DuplicateOptions::default(),
            &duplicate_stems,
            3,
            6,
            &mut |done, total| {
                direct_progress.push((done, total));
            },
        );
        assert_eq!(direct_groups.len(), 1);
        assert_eq!(direct_progress, vec![(6, 6)]);
    }
}

#[cfg(test)]
mod test_duplicate_options {
    use super::*;
    use crate::memory_index::MemoryIndex;
    use crate::types::{IndexedVolume, VolumeType};

    /// Build an in-memory database holding files with the given names and sizes under `/data`.
    fn database_with(files: &[(&str, u64)]) -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "vol".to_string(),
                "/data".to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for (index, (name, size)) in files.iter().enumerate() {
            let mut entry = FileEntry::new(volume_id, (*name).to_string(), format!("/data/{index}/{name}"), false);
            entry.size = *size;
            database.insert_file(&entry).unwrap();
        }
        database
    }

    /// Group with both the database scan and the memory index and check that they agree.
    fn group_names(database: &Database, options: &DuplicateOptions) -> Vec<(String, Vec<String>)> {
        let from_database = database.find_duplicates_with_options(options, |_, _| {}).unwrap();
        let memory_index = MemoryIndex::load_from_database(database).unwrap();
        assert_eq!(memory_index.find_duplicates_with_options(options), from_database);
        from_database
            .into_iter()
            .map(|(key, files)| (key, files.into_iter().map(|file| file.name).collect()))
            .collect()
    }

    #[test]
    fn stem_mode_is_the_default_and_keeps_exact_stems_apart() {
        let database = database_with(&[("Movie.1080p.mkv", 10), ("Movie.720p.mp4", 20), ("movie.1080p.MP4", 30)]);

        let groups = group_names(&database, &DuplicateOptions::default());

        assert_eq!(
            groups,
            vec![(
                "movie.1080p".to_string(),
                vec!["Movie.1080p.mkv".to_string(), "movie.1080p.MP4".to_string()]
            )]
        );
        assert_eq!(database.find_duplicates().unwrap().len(), 1);
    }

    #[test]
    fn normalized_mode_groups_resolution_and_codec_variants() {
        let database = database_with(&[
            ("Movie.2160p.x265.mkv", 10),
            ("Movie.1080p.mp4", 20),
            ("movie.mkv", 30),
            ("Other.mkv", 40),
        ]);

        let groups = group_names(&database, &DuplicateOptions::new(DuplicateMatch::Normalized));

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "movie");
        assert_eq!(groups[0].1.len(), 3);
    }

    #[test]
    fn normalized_mode_handles_dotfiles_and_unicode() {
        let database = database_with(&[
            (".gitignore", 1),
            (".GITIGNORE", 2),
            ("Élan.1080p.mkv", 3),
            ("élan.mp4", 4),
        ]);

        let groups = group_names(&database, &DuplicateOptions::new(DuplicateMatch::Normalized));

        let keys: Vec<&str> = groups.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["gitignore", "élan"],
            "normalizing trims leading separators like dupefind"
        );
    }

    #[test]
    fn size_mode_groups_equal_sizes_and_skips_empty_files() {
        let database = database_with(&[
            ("a.bin", 2048),
            ("b.dat", 2048),
            ("c.txt", 0),
            ("d.txt", 0),
            ("e.bin", 10),
        ]);

        let groups = group_names(&database, &DuplicateOptions::new(DuplicateMatch::Size));

        assert_eq!(groups.len(), 1);
        assert_eq!(DuplicateOptions::size_of_key(&groups[0].0), Some(2048));
        assert_eq!(groups[0].1, vec!["a.bin".to_string(), "b.dat".to_string()]);
    }

    #[test]
    fn size_groups_are_ordered_by_numeric_size() {
        let database = database_with(&[("a", 900), ("b", 900), ("c", 10_000), ("d", 10_000)]);

        let groups = group_names(&database, &DuplicateOptions::new(DuplicateMatch::Size));

        let sizes: Vec<Option<u64>> = groups
            .iter()
            .map(|(key, _)| DuplicateOptions::size_of_key(key))
            .collect();
        assert_eq!(sizes, vec![Some(900), Some(10_000)]);
    }

    #[test]
    fn min_size_leaves_out_small_files_in_every_mode() {
        let database = database_with(&[("clip.mkv", 100), ("clip.mp4", 100), ("clip.avi", 5000)]);

        for match_mode in [DuplicateMatch::Stem, DuplicateMatch::Normalized, DuplicateMatch::Size] {
            let options = DuplicateOptions {
                match_mode,
                min_size: 1000,
            };
            assert!(group_names(&database, &options).is_empty(), "{match_mode:?}");
        }
        let stem_groups = group_names(&database, &DuplicateOptions::default());
        assert_eq!(stem_groups[0].1.len(), 3);
    }

    #[test]
    fn directories_and_deleted_files_are_left_out_in_every_mode() {
        let database = database_with(&[("clip.mkv", 100), ("clip.mp4", 100), ("clip.avi", 100)]);
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        let mut directory = FileEntry::new(volume_id, "clip".to_string(), "/data/clip".to_string(), true);
        directory.size = 100;
        database.insert_file(&directory).unwrap();
        let mut memory_index = MemoryIndex::load_from_database(&database).unwrap();
        assert!(memory_index.delete_file_by_path("/data/2/clip.avi"));

        for match_mode in [DuplicateMatch::Stem, DuplicateMatch::Normalized, DuplicateMatch::Size] {
            for min_size in [0, 1] {
                let options = DuplicateOptions { match_mode, min_size };
                let groups = memory_index.find_duplicates_with_options(&options);
                let names: Vec<&str> = groups
                    .iter()
                    .flat_map(|(_, files)| files.iter().map(|file| file.name.as_str()))
                    .collect();
                assert_eq!(names, ["clip.mkv", "clip.mp4"], "{match_mode:?} {min_size}");
            }
        }
    }

    #[cfg(feature = "ipc")]
    #[test]
    fn ipc_queries_filter_by_drive_and_limit_the_groups() {
        use crate::ipc::DuplicatesQuery;

        let database = database_with(&[("a.mkv", 10), ("a.mp4", 10), ("b.mkv", 20), ("b.mp4", 20)]);
        let memory_index = MemoryIndex::load_from_database(&database).unwrap();
        let query = |drives: Vec<String>, limit: Option<usize>| DuplicatesQuery {
            drives,
            limit,
            options: DuplicateOptions::default(),
            path_mappings: HashMap::new(),
        };

        let all = memory_index.execute_duplicates(&query(Vec::new(), None));
        let limited = memory_index.execute_duplicates(&query(Vec::new(), Some(1)));
        let other_drive = memory_index.execute_duplicates(&query(vec!["Q:".to_string()], None));

        let stems: Vec<&str> = all.iter().map(|group| group.stem.as_str()).collect();
        assert_eq!(stems, ["a", "b"]);
        assert!(all.iter().all(|group| group.files.len() == 2));
        assert_eq!(limited.len(), 1);
        assert_eq!(other_drive, Vec::new());
    }

    #[cfg(feature = "ipc")]
    #[test]
    fn ipc_queries_find_the_files_of_a_mapped_share_by_their_drive() {
        use crate::ipc::DuplicatesQuery;

        let database = Database::open_in_memory().unwrap();
        let volume = IndexedVolume::new("NAS".into(), r"\\NAS\Share".into(), VolumeType::Network);
        let volume_id = database.upsert_volume(&volume).unwrap();
        for name in ["a.mkv", "a.mp4"] {
            let path = format!(r"\\NAS\Share\{name}");
            database
                .insert_file(&FileEntry::new(volume_id, name.into(), path, false))
                .unwrap();
        }
        let memory_index = MemoryIndex::load_from_database(&database).unwrap();
        let query = |drive: &str| DuplicatesQuery {
            drives: vec![drive.to_string()],
            limit: None,
            options: DuplicateOptions::default(),
            path_mappings: HashMap::from([(r"\\nas\share".to_string(), "X:".to_string())]),
        };

        assert_eq!(memory_index.execute_duplicates(&query("X")).len(), 1);
        assert_eq!(memory_index.execute_duplicates(&query("C")), Vec::new());
    }

    #[test]
    fn write_key_reports_excluded_files() {
        let mut buffer = String::new();
        let size_options = DuplicateOptions::new(DuplicateMatch::Size);

        assert!(!size_options.write_key("empty.txt", 0, &mut buffer));
        assert!(size_options.write_key("data.bin", 42, &mut buffer));
        assert_eq!(buffer, "00000000000000000042");
        assert!(DuplicateOptions::default().write_key("Report.PDF", 0, &mut buffer));
        assert_eq!(buffer, "report");
    }
}

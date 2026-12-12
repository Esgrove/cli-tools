//! Reading the files indexed below a directory.
//!
//! [`Database::files_under_path`] resolves the stored spelling of a root
//! and reads its subtree with lexicographic prefix range scans of the files table inside one read transaction,
//! so tools can take their candidate files from the index instead of walking the directories.

use std::borrow::Cow;

use anyhow::{Context, Result};
use redb::{ReadTransaction, ReadableDatabase, ReadableTable};

use super::Database;
use super::schema::{
    FILES_BY_FOLDED_PATH_TABLE, FILES_TABLE, META_SECONDARY_INDEXES_DROPPED, META_TABLE, StoredFile, VOLUMES_TABLE,
    unique_stored_path_ignoring_case,
};
use super::write_scope::{descendant_directory_spellings, subtree_range_bounds, windows_backslash_spelling};
use crate::scope::{is_path_within_root, is_unix_path_key};
use crate::types::FileEntry;

impl Database {
    /// Return the indexed files strictly below the directory `root`, without directories, in `full_path` order.
    ///
    /// Only entries on a path component boundary match, so `/data/a` never matches `/data/ab`.
    /// A Windows-style root matches regardless of letter case and separator style.
    /// Its stored spelling comes from its own entry, from the mount point of the volume it is the root of,
    /// or from the entries indexed under it.
    /// A Unix root compares exactly.
    /// Returns nothing for an empty root or a root without indexed entries below it.
    ///
    /// # Errors
    /// Returns an error if the read transaction or a table read fails.
    pub fn files_under_path(&self, root: &str) -> Result<Vec<FileEntry>> {
        let read_transaction = self.database.begin_read().context("Failed to begin subtree read")?;
        let files_table = read_transaction.open_table(FILES_TABLE)?;
        if is_unix_path_key(root) {
            return collect_files_below(&files_table, root.trim_end_matches('/'), &['/']);
        }
        let trimmed_root = root.trim_end_matches(['\\', '/']);
        if trimmed_root.is_empty() {
            return Ok(Vec::new());
        }
        let stored_root = stored_root_spelling(&read_transaction, &files_table, trimmed_root)?
            .map_or_else(|| windows_backslash_spelling(trimmed_root), Cow::Owned);
        collect_files_below(&files_table, &stored_root, &['\\', '/'])
    }
}

/// Return the spelling the index stores for the Windows-style directory `root`, ignoring letter case.
///
/// The spelling comes from the entry at exactly `root`, else from the volume whose mount point `root` is,
/// else from the one entry of `root` in another letter case, else from the first entry indexed under it.
/// Only the first two are available while a clean scan has the folded path index dropped.
fn stored_root_spelling<T>(read_transaction: &ReadTransaction, files_table: &T, root: &str) -> Result<Option<String>>
where
    T: ReadableTable<&'static str, cli_tools_db::PostcardValue<StoredFile>>,
{
    let backslash_root = windows_backslash_spelling(root);
    for spelling in [backslash_root.as_ref(), root] {
        if files_table.get(spelling)?.is_some() {
            return Ok(Some(spelling.to_string()));
        }
    }

    let volumes_table = read_transaction.open_table(VOLUMES_TABLE)?;
    for row in volumes_table.iter()? {
        let (_, volume_guard) = row?;
        let mount_point = volume_guard.value().mount_point;
        if is_path_within_root(root, &mount_point) && is_path_within_root(&mount_point, root) {
            return Ok(Some(mount_point.trim_end_matches(['\\', '/']).to_string()));
        }
    }

    let secondary_dropped = read_transaction
        .open_table(META_TABLE)?
        .get(META_SECONDARY_INDEXES_DROPPED)?
        .is_some_and(|guard| guard.value() != 0);
    if secondary_dropped {
        return Ok(None);
    }
    let folded_table = read_transaction.open_multimap_table(FILES_BY_FOLDED_PATH_TABLE)?;
    if let Some(spelling) = unique_stored_path_ignoring_case(&folded_table, &backslash_root)? {
        return Ok(Some(spelling));
    }
    Ok(descendant_directory_spellings(&folded_table, &backslash_root, 1)?.pop())
}

/// Collect the files of `table` whose path starts with `root` followed by one of `separators`.
///
/// Each separator gives its own range, and the ranges never overlap.
fn collect_files_below<T>(table: &T, root: &str, separators: &[char]) -> Result<Vec<FileEntry>>
where
    T: ReadableTable<&'static str, cli_tools_db::PostcardValue<StoredFile>>,
{
    let mut files = Vec::new();
    for separator in separators {
        let (start, end) = subtree_range_bounds(root, *separator);
        for row in table.range(start.as_str()..end.as_str())? {
            let (path_guard, file_guard) = row?;
            let stored = file_guard.value();
            if !stored.is_directory {
                files.push(stored.into_entry(path_guard.value().to_string()));
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod test_files_under_path {
    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    /// Entry kind of a test path.
    #[derive(Clone, Copy)]
    enum Kind {
        File,
        Directory,
    }

    /// Open an in-memory index with one volume mounted at `mount_point` holding `entries`.
    fn database_with_entries(mount_point: &str, entries: &[(&str, Kind)]) -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), mount_point.into(), VolumeType::Ntfs))
            .unwrap();
        let entries: Vec<FileEntry> = entries
            .iter()
            .map(|(path, kind)| {
                let name = path.rsplit(['\\', '/']).next().unwrap().to_string();
                FileEntry::new(volume_id, name, (*path).to_string(), matches!(kind, Kind::Directory))
            })
            .collect();
        database.insert_files_batch(&entries).unwrap();
        database
    }

    /// The full paths of the files `database` returns under `root`.
    fn paths_under(database: &Database, root: &str) -> Vec<String> {
        database
            .files_under_path(root)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    /// A Windows volume at `C:` with a nested tree and a sibling directory sharing a name prefix.
    fn windows_tree() -> Database {
        database_with_entries(
            "C:",
            &[
                (r"C:\top.txt", Kind::File),
                (r"C:\Data", Kind::Directory),
                (r"C:\Data\a.txt", Kind::File),
                (r"C:\Data\Sub", Kind::Directory),
                (r"C:\Data\Sub\b.txt", Kind::File),
                (r"C:\Data\Sub\Deeper", Kind::Directory),
                (r"C:\Data\Sub\Deeper\c.txt", Kind::File),
                (r"C:\DataSibling", Kind::Directory),
                (r"C:\DataSibling\d.txt", Kind::File),
                (r"C:\Data.txt", Kind::File),
                (r"C:\Empty", Kind::Directory),
            ],
        )
    }

    #[test]
    fn returns_the_files_of_a_nested_tree_without_directories() {
        let database = windows_tree();

        assert_eq!(
            paths_under(&database, r"C:\Data"),
            vec![r"C:\Data\Sub\Deeper\c.txt", r"C:\Data\Sub\b.txt", r"C:\Data\a.txt"]
        );
        assert_eq!(
            paths_under(&database, r"C:\Data\Sub"),
            vec![r"C:\Data\Sub\Deeper\c.txt", r"C:\Data\Sub\b.txt"]
        );
    }

    #[test]
    fn excludes_siblings_that_share_a_name_prefix() {
        let database = windows_tree();

        let paths = paths_under(&database, r"C:\Data");

        assert!(!paths.iter().any(|path| path.starts_with(r"C:\DataSibling")));
        assert!(!paths.contains(&r"C:\Data.txt".to_string()));
    }

    #[test]
    fn excludes_unix_siblings_that_share_a_name_prefix() {
        let database = database_with_entries(
            "/data",
            &[
                ("/data/a", Kind::Directory),
                ("/data/a/one.txt", Kind::File),
                ("/data/a/nested/two.txt", Kind::File),
                ("/data/ab", Kind::Directory),
                ("/data/ab/three.txt", Kind::File),
                ("/data/a.txt", Kind::File),
            ],
        );

        assert_eq!(
            paths_under(&database, "/data/a"),
            vec!["/data/a/nested/two.txt", "/data/a/one.txt"]
        );
        assert_eq!(
            paths_under(&database, "/data/a/"),
            vec!["/data/a/nested/two.txt", "/data/a/one.txt"]
        );
    }

    #[test]
    fn unix_roots_compare_letter_case_exactly() {
        let database = database_with_entries("/data", &[("/data/Media/clip.mkv", Kind::File)]);

        assert_eq!(paths_under(&database, "/data/media"), Vec::<String>::new());
        assert_eq!(paths_under(&database, "/data/Media"), vec!["/data/Media/clip.mkv"]);
    }

    #[test]
    fn the_unix_file_system_root_returns_every_file() {
        let database = database_with_entries(
            "/",
            &[
                ("/a.txt", Kind::File),
                ("/data", Kind::Directory),
                ("/data/b.txt", Kind::File),
            ],
        );

        assert_eq!(paths_under(&database, "/"), vec!["/a.txt", "/data/b.txt"]);
    }

    #[test]
    fn a_drive_root_returns_every_file_of_the_drive() {
        let database = windows_tree();
        let expected = vec![
            r"C:\Data.txt",
            r"C:\DataSibling\d.txt",
            r"C:\Data\Sub\Deeper\c.txt",
            r"C:\Data\Sub\b.txt",
            r"C:\Data\a.txt",
            r"C:\top.txt",
        ];

        assert_eq!(paths_under(&database, r"C:\"), expected);
        assert_eq!(paths_under(&database, "C:"), expected);
        assert_eq!(paths_under(&database, "C:/"), expected);
    }

    #[test]
    fn a_volume_root_takes_the_spelling_of_its_mount_point() {
        let database = database_with_entries(
            r"\\NAS\Share",
            &[
                (r"\\NAS\Share\a.txt", Kind::File),
                (r"\\NAS\Share\dir\b.txt", Kind::File),
            ],
        );

        assert_eq!(
            paths_under(&database, r"\\nas\share\"),
            vec![r"\\NAS\Share\a.txt", r"\\NAS\Share\dir\b.txt"]
        );
    }

    #[test]
    fn a_root_without_entries_returns_nothing() {
        let database = windows_tree();

        assert_eq!(paths_under(&database, r"C:\Empty"), Vec::<String>::new());
        assert_eq!(paths_under(&database, r"C:\Missing"), Vec::<String>::new());
        assert_eq!(paths_under(&database, r"D:\"), Vec::<String>::new());
        assert_eq!(paths_under(&database, ""), Vec::<String>::new());
    }

    #[test]
    fn a_file_root_returns_nothing() {
        let database = windows_tree();

        assert_eq!(paths_under(&database, r"C:\Data\a.txt"), Vec::<String>::new());
    }

    #[test]
    fn forward_slashes_in_a_windows_root_match_the_stored_backslashes() {
        let database = windows_tree();

        assert_eq!(
            paths_under(&database, "C:/Data/Sub/"),
            vec![r"C:\Data\Sub\Deeper\c.txt", r"C:\Data\Sub\b.txt"]
        );
    }

    #[test]
    fn a_root_without_its_own_entry_matches_through_its_descendants() {
        let database = database_with_entries(
            "C:",
            &[
                (r"C:\Media\Show\clip.mkv", Kind::File),
                (r"C:\Media\Show\Extra\bonus.mkv", Kind::File),
            ],
        );

        assert_eq!(
            paths_under(&database, r"C:\Media\Show"),
            vec![r"C:\Media\Show\Extra\bonus.mkv", r"C:\Media\Show\clip.mkv"]
        );
    }

    #[test]
    fn falls_back_to_the_given_spelling_while_the_secondary_indexes_are_dropped() {
        let database = windows_tree();
        database.drop_secondary_file_indexes().unwrap();

        assert_eq!(paths_under(&database, r"C:\Data\Sub").len(), 2);
        assert_eq!(paths_under(&database, "c:").len(), 6);
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_files_under_path_ignoring_case {
    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    /// Open an in-memory index with files at `paths` on one volume mounted at `C:`.
    fn database_with_files(paths: &[&str]) -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("VOL1".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let entries: Vec<FileEntry> = paths
            .iter()
            .map(|path| {
                let name = path.rsplit('\\').next().unwrap().to_string();
                FileEntry::new(volume_id, name, (*path).to_string(), false)
            })
            .collect();
        database.insert_files_batch(&entries).unwrap();
        database
    }

    /// The full paths of the files `database` returns under `root`.
    fn paths_under(database: &Database, root: &str) -> Vec<String> {
        database
            .files_under_path(root)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    #[test]
    fn a_root_in_another_letter_case_matches_the_stored_spelling() {
        let mut database = database_with_files(&[r"C:\Média\Show\clip.mkv", r"C:\MédiaX\other.mkv"]);
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        database
            .insert_files_batch(&[FileEntry::new(volume_id, "Média".into(), r"C:\Média".into(), true)])
            .unwrap();

        assert_eq!(paths_under(&database, r"c:\MÉDIA"), vec![r"C:\Média\Show\clip.mkv"]);
        assert_eq!(
            paths_under(&database, "c:/média/show/"),
            vec![r"C:\Média\Show\clip.mkv"]
        );
    }

    #[test]
    fn a_drive_root_in_lowercase_matches_the_mount_point() {
        let database = database_with_files(&[r"C:\a.txt", r"C:\dir\b.txt"]);

        assert_eq!(paths_under(&database, r"c:\"), vec![r"C:\a.txt", r"C:\dir\b.txt"]);
    }
}

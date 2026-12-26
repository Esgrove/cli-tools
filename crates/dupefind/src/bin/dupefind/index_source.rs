//! Candidate files read from the filefind index instead of a directory walk.
//!
//! The index lists every file below a root at any depth,
//! so this module applies the same rules as the walk:
//! the configured extensions, direct children only unless recursing,
//! and no hidden entries, system directories, or "Duplicates" directories below the root.
//! Groups built from the index are checked against the file system afterwards,
//! since the index can still list a file that was deleted moments ago.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use rayon::iter::{IntoParallelIterator, ParallelIterator};

use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};
use filefind_common::FileEntry;

/// Name of the directory that dupefind moves duplicates into, which a scan never descends into.
const DUPLICATES_DIRECTORY: &str = "Duplicates";

/// Files read from the index, and what the caller still has to do itself.
pub struct IndexedCandidates {
    /// Candidate files below the covered roots.
    pub files: Vec<DupeFileInfo>,
    /// Roots the index does not cover, which the caller walks instead.
    pub unindexed_roots: Vec<PathBuf>,
    /// Problems to report, such as queued index changes that could not be applied.
    pub warnings: Vec<String>,
}

/// Rules that decide which indexed files become duplicate candidates.
pub struct IndexSelection<'a> {
    /// Roots the files must be below. Empty means every indexed file.
    pub roots: &'a [PathBuf],
    /// Include files at any depth below a root, not only its direct children.
    pub recurse: bool,
    /// Lowercase extensions to include.
    pub extensions: &'a [String],
}

impl IndexSelection<'_> {
    /// Duplicate candidates among `entries`, in path order.
    #[must_use]
    pub fn select(&self, entries: Vec<FileEntry>) -> Vec<DupeFileInfo> {
        let mut files: Vec<DupeFileInfo> = entries
            .into_par_iter()
            .filter(|entry| !entry.is_directory)
            .filter_map(|entry| {
                let path = PathBuf::from(entry.full_path);
                let extension = cli_tools_common::path_to_file_extension_string(&path);
                (self.extensions.contains(&extension) && self.includes(&path))
                    .then(|| DupeFileInfo::new(path, extension))
            })
            .collect();
        sort_and_deduplicate(&mut files);
        files
    }

    /// Whether a directory the index does not cover has files the walk of a root would include.
    ///
    /// The index also reports excluded directories below the roots, which follow the rules of the walk,
    /// so they are left out without recursion and when the walk would never descend into them.
    fn includes_directory(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| {
            path == root
                || self.recurse
                    && relative_names(path, root).is_some_and(|mut names| {
                        // The visibility check takes the last name as a file, so give the directory one.
                        names.push(OsStr::new("file"));
                        names_are_visible(&names)
                    })
        })
    }

    /// Whether a file path passes the root, depth, and skip rules.
    fn includes(&self, path: &Path) -> bool {
        if self.roots.is_empty() {
            let names: Vec<&OsStr> = path
                .components()
                .filter_map(|component| match component {
                    Component::Normal(name) => Some(name),
                    _ => None,
                })
                .collect();
            return names_are_visible(&names);
        }
        self.roots.iter().any(|root| {
            relative_names(path, root)
                .is_some_and(|names| (self.recurse || names.len() == 1) && names_are_visible(&names))
        })
    }
}

/// Read the duplicate candidates below `roots` from the user's filefind index.
///
/// # Errors
/// Returns an error if the index does not exist or cannot be read.
pub fn read_indexed_candidates(selection: &IndexSelection) -> anyhow::Result<IndexedCandidates> {
    let indexed = filefind_common::read_default_index_files(selection.roots)?;
    Ok(IndexedCandidates {
        files: selection.select(indexed.files),
        unindexed_roots: indexed
            .uncovered_roots
            .into_iter()
            .filter(|root| selection.includes_directory(root))
            .collect(),
        warnings: indexed.warnings,
    })
}

/// Drop the files that no longer exist, and the groups left with fewer than two files.
#[must_use]
pub fn drop_missing_files(groups: Vec<DuplicateGroup>) -> Vec<DuplicateGroup> {
    groups
        .into_par_iter()
        .filter_map(|mut group| {
            group.files.retain(|file| file.path.is_file());
            (group.files.len() > 1).then_some(group)
        })
        .collect()
}

/// Sort files by path and list each file once.
///
/// A file listed twice would form a duplicate group with itself.
/// On Windows the comparison ignores letter case, since the index, the config of the daemon,
/// and the arguments can each spell a directory in another way.
pub fn sort_and_deduplicate(files: &mut Vec<DupeFileInfo>) {
    files.sort_by(|left, right| left.path.cmp(&right.path));
    if cfg!(windows) {
        let mut seen_paths = HashSet::with_capacity(files.len());
        files.retain(|file| seen_paths.insert(file.path.to_string_lossy().to_lowercase()));
    } else {
        files.dedup_by(|left, right| left.path == right.path);
    }
}

/// The names of `path` below `root`, or `None` when `path` is not strictly below it.
///
/// On Windows the comparison ignores letter case, since the index keeps the stored spelling of a path.
fn relative_names<'a>(path: &'a Path, root: &Path) -> Option<Vec<&'a OsStr>> {
    let mut path_components = path.components();
    for root_component in root.components() {
        let path_component = path_components.next()?;
        if !components_match(path_component, root_component) {
            return None;
        }
    }
    let names: Vec<&OsStr> = path_components
        .map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!names.is_empty()).then_some(names)
}

/// Whether two path components name the same entry.
fn components_match(left: Component, right: Component) -> bool {
    if cfg!(windows) {
        left.as_os_str().to_string_lossy().to_lowercase() == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

/// Whether no name is hidden, and no directory name is a system or "Duplicates" directory.
///
/// The last name is the file itself.
fn names_are_visible(names: &[&OsStr]) -> bool {
    let Some((file_name, directories)) = names.split_last() else {
        return false;
    };
    !cli_tools_common::is_hidden_path(Path::new(file_name))
        && directories.iter().all(|directory| {
            let directory = Path::new(directory);
            !cli_tools_common::is_hidden_path(directory)
                && !cli_tools_common::is_system_directory_path(directory)
                && !directory.as_os_str().eq_ignore_ascii_case(DUPLICATES_DIRECTORY)
        })
}

#[cfg(test)]
mod test_index_selection {
    use super::*;

    fn entry(path: &Path) -> FileEntry {
        FileEntry::new(
            1,
            path.file_name().unwrap().to_string_lossy().into_owned(),
            path.to_string_lossy().into_owned(),
            false,
        )
    }

    fn selected(roots: &[PathBuf], recurse: bool, paths: &[PathBuf]) -> Vec<PathBuf> {
        let extensions = vec!["mp4".to_string(), "mkv".to_string()];
        let selection = IndexSelection {
            roots,
            recurse,
            extensions: &extensions,
        };
        selection
            .select(paths.iter().map(|path| entry(path)).collect())
            .into_iter()
            .map(|file| file.path)
            .collect()
    }

    fn root() -> PathBuf {
        std::env::temp_dir().join("dupefind-index-root")
    }

    #[test]
    fn a_file_in_two_spellings_is_listed_once() {
        let path = root().join("Movies").join("a.mp4");
        let other_spelling = PathBuf::from(path.to_string_lossy().to_uppercase());
        let mut files: Vec<DupeFileInfo> = [path.clone(), other_spelling, path]
            .map(|path| DupeFileInfo::new(path, "mp4".to_string()))
            .into();

        sort_and_deduplicate(&mut files);

        assert_eq!(files.len(), if cfg!(windows) { 1 } else { 2 });
    }

    #[test]
    fn keeps_only_direct_children_without_recursion() {
        let root = root();
        let paths = [root.join("a.mp4"), root.join("nested").join("b.mp4")];
        assert_eq!(
            selected(std::slice::from_ref(&root), false, &paths),
            vec![root.join("a.mp4")]
        );
    }

    #[test]
    fn keeps_every_depth_when_recursing() {
        let root = root();
        let paths = [root.join("a.mp4"), root.join("nested").join("deeper").join("b.mkv")];
        assert_eq!(selected(&[root], true, &paths), paths.to_vec());
    }

    #[test]
    fn filters_by_extension() {
        let root = root();
        let paths = [root.join("a.mp4"), root.join("notes.txt"), root.join("B.MKV")];
        assert_eq!(
            selected(std::slice::from_ref(&root), false, &paths),
            vec![root.join("B.MKV"), root.join("a.mp4")]
        );
    }

    #[test]
    fn skips_hidden_system_and_duplicates_directories_below_the_root() {
        let root = root().join(".visible-root");
        let paths = [
            root.join("kept.mp4"),
            root.join(".hidden.mp4"),
            root.join(".cache").join("a.mp4"),
            root.join("$RECYCLE.BIN").join("a.mp4"),
            root.join("duplicates").join("a.mp4"),
            root.join("shows").join("kept.mkv"),
        ];
        assert_eq!(
            selected(std::slice::from_ref(&root), true, &paths),
            vec![root.join("kept.mp4"), root.join("shows").join("kept.mkv")]
        );
    }

    #[test]
    fn ignores_files_outside_the_roots_and_sibling_prefixes() {
        let root = root().join("data").join("a");
        let paths = [
            root.join("in.mp4"),
            root.parent().unwrap().join("ab").join("out.mp4"),
            root.parent().unwrap().join("out.mp4"),
        ];
        assert_eq!(
            selected(std::slice::from_ref(&root), true, &paths),
            vec![root.join("in.mp4")]
        );
    }

    #[test]
    fn overlapping_roots_list_each_file_once() {
        let root = root();
        let nested = root.join("nested");
        let paths = [nested.join("a.mp4")];
        assert_eq!(
            selected(&[root, nested.clone()], true, &paths),
            vec![nested.join("a.mp4")]
        );
    }

    #[test]
    fn without_roots_every_visible_file_is_selected() {
        let root = root();
        let paths = [
            root.join("a.mp4"),
            root.join("deep").join("b.mp4"),
            root.join(".git").join("c.mp4"),
        ];
        assert_eq!(
            selected(&[], false, &paths),
            vec![root.join("a.mp4"), root.join("deep").join("b.mp4")]
        );
    }

    #[cfg(windows)]
    #[test]
    fn root_letter_case_is_ignored_on_windows() {
        let root = PathBuf::from(r"C:\Media\Shows");
        let paths = [PathBuf::from(r"c:\media\SHOWS\a.mp4")];
        assert_eq!(selected(&[root], false, &paths), paths.to_vec());
    }
}

#[cfg(test)]
mod test_drop_missing_files {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    fn group(paths: &[PathBuf]) -> DuplicateGroup {
        DuplicateGroup::new(
            "key".to_string(),
            paths
                .iter()
                .map(|path| DupeFileInfo::new(path.clone(), "mp4".to_string()))
                .collect(),
        )
    }

    #[test]
    fn keeps_groups_whose_files_all_exist() {
        let tree = TempTree::new();
        let first = tree.file_with("a/Show.mp4", "one");
        let second = tree.file_with("b/Show.mp4", "two");
        let groups = drop_missing_files(vec![group(&[first, second])]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
    }

    #[test]
    fn drops_missing_files_and_groups_left_with_one_file() {
        let tree = TempTree::new();
        let first = tree.file_with("a/Show.mp4", "one");
        let second = tree.file_with("b/Show.mp4", "two");
        let third = tree.file_with("c/Show.mp4", "three");
        let lonely = tree.file_with("d/Other.mp4", "four");
        let missing = tree.join("gone/Show.mp4");
        let groups = drop_missing_files(vec![
            group(&[first, missing.clone(), second, third]),
            group(&[lonely, tree.join("gone/Other.mp4")]),
        ]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 3);
        assert!(groups[0].files.iter().all(|file| file.path != missing));
    }
}

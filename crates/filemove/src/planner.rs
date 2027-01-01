//! Expanding the sources of a job into the directories and files to transfer.
//!
//! [`Planner`] is an iterator, so the first files are transferred while it still walks the rest.
//! A directory that can move as a whole is planned as one rename,
//! and is expanded into its files only when [`Planner::expand`] is called because the rename failed.
//! The planner reads the file system and never changes it.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use cli_tools_common::{TargetReservations, paths_refer_to_same_entry, physical_drive};
use walkdir::WalkDir;

use crate::conflict::free_numbered_path;
use crate::job::{FileOutcome, FileResult, JobSource, Operation, TransferJob};

/// Why a link to a folder is not transferred.
pub(crate) const FOLDER_LINK_REASON: &str =
    "Links to folders are not copied. Transfer the folder that it points to instead";

/// One file to transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    /// Absolute path of the source.
    pub source: PathBuf,
    /// Absolute path of the target.
    pub target: PathBuf,
    /// Size of the source in bytes when it was planned.
    pub size: u64,
    /// Modification time of the source, when the file system knows it.
    pub modified: Option<SystemTime>,
    /// Whether a rename can move the file, because the source and the target are on one volume.
    pub can_rename: bool,
    /// Whether another file of the same job goes to the same target.
    pub duplicate: bool,
}

/// A directory to create or to rename as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDirectory {
    /// Absolute path of the source.
    pub source: PathBuf,
    /// Absolute path of the target.
    pub target: PathBuf,
}

/// Iterator over everything a job has to do, with every directory before its contents.
pub struct Planner<'a> {
    /// The job being planned.
    job: &'a TransferJob,
    /// Sources that are not planned yet.
    sources: VecDeque<JobSource>,
    /// The directory being walked.
    walk: Option<DirectoryWalk>,
    /// Targets of the files planned so far.
    reservations: Arc<Mutex<TargetReservations>>,
    /// Volume of the target directory, when it can be found.
    target_volume: Option<String>,
    /// Lowercase paths of the sources inside the target directory, whose files the job must not replace.
    sources_below_target: HashSet<String>,
}

/// The walk of one source directory.
struct DirectoryWalk {
    /// Entries that are not planned yet.
    entries: walkdir::IntoIter,
    /// The directory being walked.
    source: PathBuf,
    /// Where it goes.
    target: PathBuf,
    /// Whether the files can be renamed into the target.
    can_rename: bool,
}

/// One step of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanItem {
    /// Rename a whole directory. Pass it to [`Planner::expand`] when the rename fails.
    RenameDirectory(PlannedDirectory),
    /// Create a directory, if it is missing, before the files in it.
    CreateDirectory(PlannedDirectory),
    /// Transfer a file or a symbolic link.
    File(PlannedFile),
    /// A source that is skipped or cannot be transferred.
    Unplanned(FileResult),
}

impl<'a> Planner<'a> {
    /// Create the planner of a job.
    #[must_use]
    pub fn new(job: &'a TransferJob) -> Self {
        Self {
            job,
            sources: job.sources.iter().cloned().collect(),
            walk: None,
            reservations: Arc::default(),
            target_volume: volume_of(&job.target),
            sources_below_target: job
                .sources
                .iter()
                .map(|source| lowercase(&source.path))
                .filter(|path| Path::new(path).starts_with(lowercase(&job.target)))
                .collect(),
        }
    }

    /// The targets of the files planned so far, for choosing other names that stay free.
    #[must_use]
    pub fn reservations(&self) -> Arc<Mutex<TargetReservations>> {
        Arc::clone(&self.reservations)
    }

    /// Plan the contents of a directory whose rename failed, before anything else.
    pub fn expand(&mut self, directory: PlannedDirectory) {
        self.walk = Some(DirectoryWalk {
            entries: WalkDir::new(&directory.source).sort_by_file_name().into_iter(),
            source: directory.source,
            target: directory.target,
            can_rename: true,
        });
    }

    /// Plan one source, starting a walk when it is a directory.
    fn plan_source(&mut self, source: JobSource) -> Option<PlanItem> {
        let mut target = self.job.target.join(&source.relative_target);
        if self.job.excluded.contains(&source.path) {
            return None;
        }
        let metadata = match fs::symlink_metadata(&source.path) {
            Ok(metadata) => metadata,
            Err(error) => return Some(failed(source.path, target, &error)),
        };
        if paths_refer_to_same_entry(&source.path, &target) {
            if self.job.operation == Operation::Move {
                let outcome = FileOutcome::Skipped("Already in the target directory".to_string());
                return Some(unplanned(source.path, target, outcome));
            }
            // A copy into its own directory gets a new name, as in Explorer.
            let is_free = |path: &Path| !self.is_reserved(path) && fs::symlink_metadata(path).is_err();
            target = free_numbered_path(&target, metadata.is_dir(), is_free).unwrap_or(target);
        }
        let can_rename = self.job.operation == Operation::Move
            && self.target_volume.is_some()
            && volume_of(&source.path) == self.target_volume;
        if !can_rename && metadata.is_symlink() && is_folder_link(&source.path) {
            let outcome = FileOutcome::Failed(FOLDER_LINK_REASON.to_string());
            return Some(unplanned(source.path, target, outcome));
        }
        if !metadata.is_dir() {
            return Some(self.plan_file(
                source.path,
                target,
                metadata.len(),
                metadata.modified().ok(),
                can_rename,
            ));
        }
        match directory_contains(&source.path, &target) {
            Ok(false) => {}
            Ok(true) => {
                let outcome = FileOutcome::Failed("The target is inside the source directory".to_string());
                return Some(unplanned(source.path, target, outcome));
            }
            Err(error) => return Some(failed(source.path, target, &error)),
        }
        let whole = can_rename && self.is_moved_whole(&source, &target);
        let directory = PlannedDirectory {
            source: source.path,
            target,
        };
        if whole {
            return Some(PlanItem::RenameDirectory(directory));
        }
        self.expand(directory);
        if let Some(walk) = &mut self.walk {
            walk.can_rename = can_rename;
        }
        None
    }

    /// Plan the next entry of the directory being walked, or finish the walk.
    fn plan_entry(&mut self) -> Option<PlanItem> {
        let walk = self.walk.as_mut()?;
        let Some(entry) = walk.entries.next() else {
            self.walk = None;
            return None;
        };
        let target_of = |path: &Path| {
            path.strip_prefix(&walk.source)
                .ok()
                .filter(|relative| !relative.as_os_str().is_empty())
                .map_or_else(|| walk.target.clone(), |relative| walk.target.join(relative))
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let source = error.path().unwrap_or(&walk.source).to_path_buf();
                let target = target_of(&source);
                return Some(failed(source, target, &error));
            }
        };
        let target = target_of(entry.path());
        let can_rename = walk.can_rename;
        if self.job.excluded.contains(entry.path()) {
            return None;
        }
        if entry.file_type().is_dir() {
            return Some(PlanItem::CreateDirectory(PlannedDirectory {
                source: entry.into_path(),
                target,
            }));
        }
        if !can_rename && entry.file_type().is_symlink() && is_folder_link(entry.path()) {
            let outcome = FileOutcome::Failed(FOLDER_LINK_REASON.to_string());
            return Some(unplanned(entry.into_path(), target, outcome));
        }
        match entry.metadata() {
            Ok(metadata) => {
                let modified = metadata.modified().ok();
                Some(self.plan_file(entry.into_path(), target, metadata.len(), modified, can_rename))
            }
            Err(error) => Some(failed(entry.into_path(), target, &error)),
        }
    }

    /// Plan one file and reserve its target.
    fn plan_file(
        &self,
        source: PathBuf,
        target: PathBuf,
        size: u64,
        modified: Option<SystemTime>,
        can_rename: bool,
    ) -> PlanItem {
        if self.is_source(&target)
            && fs::symlink_metadata(&target).is_ok()
            && !paths_refer_to_same_entry(&source, &target)
        {
            let reason = "The target is a source of the same transfer".to_string();
            return unplanned(source, target, FileOutcome::Failed(reason));
        }
        let duplicate = !self
            .reservations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reserve(&target);
        PlanItem::File(PlannedFile {
            source,
            target,
            size,
            modified,
            can_rename,
            duplicate,
        })
    }

    /// Whether `path` is a source of the job or inside one, and not left out.
    ///
    /// Replacing such a file would lose it before its own transfer.
    fn is_source(&self, path: &Path) -> bool {
        !self.sources_below_target.is_empty()
            && !self.job.excluded.contains(path)
            && Path::new(&lowercase(path))
                .ancestors()
                .filter_map(Path::to_str)
                .any(|ancestor| self.sources_below_target.contains(ancestor))
    }

    /// Whether another file of the job goes to `path`.
    fn is_reserved(&self, path: &Path) -> bool {
        let reservations = self.reservations.lock().unwrap_or_else(PoisonError::into_inner);
        reservations.contains(path)
    }

    /// Whether a directory on the volume of the target can move with one rename.
    ///
    /// It cannot when it merges with an existing directory or with another source of the job,
    /// or when some of its files stay behind.
    fn is_moved_whole(&self, source: &JobSource, target: &Path) -> bool {
        let name = lowercase(&source.relative_target);
        let same_target = self
            .job
            .sources
            .iter()
            .filter(|other| lowercase(&other.relative_target) == name)
            .count();
        same_target == 1
            && fs::symlink_metadata(target).is_err()
            && !self.job.excluded.iter().any(|path| path.starts_with(&source.path))
    }
}

impl Iterator for Planner<'_> {
    type Item = PlanItem;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let item = if self.walk.is_some() {
                self.plan_entry()
            } else {
                let source = self.sources.pop_front()?;
                self.plan_source(source)
            };
            if item.is_some() {
                return item;
            }
        }
    }
}

/// Whether every source of a job is on the volume of its target, so a move only renames.
#[must_use]
pub fn is_rename_only(job: &TransferJob) -> bool {
    if job.operation != Operation::Move {
        return false;
    }
    let target = volume_of(&job.target);
    target.is_some() && job.sources.iter().all(|source| volume_of(&source.path) == target)
}

/// Whether `path` is a junction or a symbolic link to a directory on Windows, which a copy cannot recreate.
///
/// Other platforms copy every symbolic link as a link.
pub(crate) fn is_folder_link(path: &Path) -> bool {
    #[cfg(windows)]
    let is_folder_link = |metadata: fs::Metadata| metadata.file_type().is_symlink_dir();
    #[cfg(not(windows))]
    let is_folder_link = |_: fs::Metadata| false;
    fs::symlink_metadata(path).is_ok_and(is_folder_link)
}

/// Name of the volume or the share that holds a path, which does not need to exist.
fn volume_of(path: &Path) -> Option<String> {
    // The last name is the share for a mapped drive, and the only name for a local volume.
    physical_drive(path).ok()?.names.pop()
}

/// Whether `path`, which may not exist yet, is the directory itself or inside it.
fn directory_contains(directory: &Path, path: &Path) -> io::Result<bool> {
    let directory = fs::canonicalize(directory)?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            // Everything below the closest existing ancestor is new, so it decides alone.
            Ok(ancestor) => return Ok(ancestor.starts_with(&directory)),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// The spelling of a path that is compared without regard to case.
fn lowercase(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// The plan item of a source that cannot be read.
fn failed(source: PathBuf, target: PathBuf, error: &dyn std::error::Error) -> PlanItem {
    unplanned(source, target, FileOutcome::Failed(error.to_string()))
}

/// The plan item of a source that is not transferred.
const fn unplanned(source: PathBuf, target: PathBuf, outcome: FileOutcome) -> PlanItem {
    PlanItem::Unplanned(FileResult {
        source,
        target,
        size: 0,
        outcome,
    })
}

#[cfg(test)]
mod test_planner {
    use cli_tools_common::test_support::TempTree;
    #[cfg(windows)]
    use cli_tools_common::test_support::create_junction;

    use super::*;
    use crate::options::TransferOptions;

    fn job(tree: &TempTree, operation: Operation, sources: &[&str], target: &str) -> TransferJob {
        let sources = sources.iter().map(|source| tree.join(source));
        TransferJob::new(operation, sources, &tree.join(target), TransferOptions::default()).unwrap()
    }

    /// The plan as text, with paths relative to the tree and forward slashes.
    fn describe(tree: &TempTree, items: impl IntoIterator<Item = PlanItem>) -> Vec<String> {
        let relative = |path: &Path| {
            let relative = path.strip_prefix(tree.path()).unwrap();
            relative.to_string_lossy().replace('\\', "/")
        };
        items
            .into_iter()
            .map(|item| match item {
                PlanItem::RenameDirectory(directory) => {
                    format!(
                        "rename {} -> {}",
                        relative(&directory.source),
                        relative(&directory.target)
                    )
                }
                PlanItem::CreateDirectory(directory) => format!("create {}", relative(&directory.target)),
                PlanItem::File(file) => {
                    let duplicate = if file.duplicate { " (duplicate)" } else { "" };
                    format!(
                        "file {} -> {}{duplicate}",
                        relative(&file.source),
                        relative(&file.target)
                    )
                }
                PlanItem::Unplanned(result) => format!("{:?} {}", result.outcome, relative(&result.source)),
            })
            .collect()
    }

    #[test]
    fn a_nested_tree_is_planned_with_directories_before_their_files() {
        let tree = TempTree::with_entries(&["show/season/one.mkv", "show/empty/", "show/info.txt", "clip.mkv", "to/"]);
        let job = job(&tree, Operation::Copy, &["show", "clip.mkv"], "to");
        assert_eq!(
            describe(&tree, Planner::new(&job)),
            [
                "create to/show",
                "create to/show/empty",
                "file show/info.txt -> to/show/info.txt",
                "create to/show/season",
                "file show/season/one.mkv -> to/show/season/one.mkv",
                "file clip.mkv -> to/clip.mkv",
            ]
        );
    }

    #[test]
    fn files_carry_their_size_and_time() {
        let tree = TempTree::new();
        let source = tree.file_with("clip.mkv", "12345");
        let job = job(&tree, Operation::Copy, &["clip.mkv"], "to");
        let Some(PlanItem::File(file)) = Planner::new(&job).next() else {
            unreachable!("a file is planned as a file");
        };
        assert_eq!(file.size, 5);
        assert_eq!(file.modified, fs::metadata(source).unwrap().modified().ok());
        assert!(!file.can_rename);
    }

    #[test]
    fn a_directory_moves_whole_and_is_expanded_on_request() {
        let tree = TempTree::with_entries(&["show/season/one.mkv", "clip.mkv"]);
        let job = job(&tree, Operation::Move, &["show", "clip.mkv"], "to");
        assert!(is_rename_only(&job));
        let mut planner = Planner::new(&job);

        let first = planner.next().unwrap();
        let PlanItem::RenameDirectory(directory) = first.clone() else {
            unreachable!("the whole directory is renamed, not {first:?}");
        };
        assert_eq!(describe(&tree, [first]), ["rename show -> to/show"]);

        planner.expand(directory);
        let rest: Vec<_> = planner.collect();
        assert!(
            rest.iter()
                .all(|item| !matches!(item, PlanItem::File(file) if !file.can_rename))
        );
        assert_eq!(
            describe(&tree, rest),
            [
                "create to/show",
                "create to/show/season",
                "file show/season/one.mkv -> to/show/season/one.mkv",
                "file clip.mkv -> to/clip.mkv",
            ]
        );
    }

    #[test]
    fn a_directory_that_merges_or_leaves_files_behind_does_not_move_whole() {
        let tree = TempTree::with_entries(&["show/a.txt", "show/b.txt", "to/show/", "other/"]);
        let merging = job(&tree, Operation::Move, &["show"], "to");
        assert_eq!(
            describe(&tree, Planner::new(&merging)),
            [
                "create to/show",
                "file show/a.txt -> to/show/a.txt",
                "file show/b.txt -> to/show/b.txt",
            ]
        );

        let mut excluding = job(&tree, Operation::Move, &["show"], "other");
        excluding.excluded.insert(tree.join("show/a.txt"));
        assert_eq!(
            describe(&tree, Planner::new(&excluding)),
            ["create other/show", "file show/b.txt -> other/show/b.txt"]
        );
    }

    #[test]
    fn sources_with_the_same_name_are_merged_and_marked() {
        let tree = TempTree::with_entries(&["one/show/a.txt", "two/Show/A.txt", "two/Show/b.txt"]);
        let job = job(&tree, Operation::Move, &["one/show", "two/Show"], "to");
        assert_eq!(
            describe(&tree, Planner::new(&job)),
            [
                "create to/show",
                "file one/show/a.txt -> to/show/a.txt",
                "create to/Show",
                "file two/Show/A.txt -> to/Show/A.txt (duplicate)",
                "file two/Show/b.txt -> to/Show/b.txt",
            ]
        );
    }

    #[test]
    fn a_directory_never_goes_into_itself() {
        let tree = TempTree::with_entries(&["show/season/one.mkv", "showcase/"]);
        for operation in [Operation::Copy, Operation::Move] {
            for target in ["show", "show/season", "show/new/deep"] {
                let job = job(&tree, operation, &["show"], target);
                assert_eq!(
                    describe(&tree, Planner::new(&job)),
                    ["Failed(\"The target is inside the source directory\") show"],
                    "{operation} to {target}"
                );
            }
        }
        // A name that only starts with the name of the source is another directory.
        let sibling = job(&tree, Operation::Move, &["show"], "showcase");
        assert_eq!(
            describe(&tree, Planner::new(&sibling)),
            ["rename show -> showcase/show"]
        );
    }

    #[test]
    fn a_source_inside_the_target_goes_up() {
        let tree = TempTree::with_entries(&["to/deep/show/one.mkv"]);
        let job = job(&tree, Operation::Move, &["to/deep/show"], "to");
        assert_eq!(describe(&tree, Planner::new(&job)), ["rename to/deep/show -> to/show"]);
    }

    #[test]
    fn a_copy_in_place_gets_a_new_name_and_a_move_does_nothing() {
        let tree = TempTree::with_entries(&["show/a.txt", "clip.mkv", "clip (2).mkv"]);
        let copy = job(&tree, Operation::Copy, &["show", "clip.mkv"], "");
        assert_eq!(
            describe(&tree, Planner::new(&copy)),
            [
                "create show (2)",
                "file show/a.txt -> show (2)/a.txt",
                "file clip.mkv -> clip (3).mkv",
            ]
        );
        let moved = job(&tree, Operation::Move, &["show", "clip.mkv"], "");
        assert_eq!(
            describe(&tree, Planner::new(&moved)),
            [
                "Skipped(\"Already in the target directory\") show",
                "Skipped(\"Already in the target directory\") clip.mkv",
            ]
        );
    }

    #[test]
    fn a_dot_in_a_directory_name_is_no_extension() {
        let tree = TempTree::with_entries(&["Dr. Strangelove 1964/a.txt", "v1.2/b.txt"]);
        let copy = job(&tree, Operation::Copy, &["Dr. Strangelove 1964", "v1.2"], "");
        let described = describe(&tree, Planner::new(&copy));
        assert!(
            described.contains(&"create Dr. Strangelove 1964 (2)".to_string()),
            "{described:?}"
        );
        assert!(described.contains(&"create v1.2 (2)".to_string()), "{described:?}");
        let named = copy.with_free_names().unwrap();
        let targets: Vec<_> = named
            .sources
            .iter()
            .map(|source| source.relative_target.clone())
            .collect();
        assert_eq!(
            targets,
            [PathBuf::from("Dr. Strangelove 1964 (2)"), PathBuf::from("v1.2 (2)")]
        );
    }

    #[test]
    fn a_copy_in_place_leaves_the_name_of_another_file_of_the_job_alone() {
        let tree = TempTree::with_entries(&["clip.mkv", "other/clip (2).mkv"]);
        let job = job(&tree, Operation::Copy, &["other/clip (2).mkv", "clip.mkv"], "");
        assert_eq!(
            describe(&tree, Planner::new(&job)),
            [
                "file other/clip (2).mkv -> clip (2).mkv",
                "file clip.mkv -> clip (3).mkv"
            ]
        );
    }

    #[test]
    fn planned_targets_are_reserved_for_the_caller() {
        let tree = TempTree::with_entries(&["clip.mkv", "to/"]);
        let job = job(&tree, Operation::Copy, &["clip.mkv"], "to");
        let mut planner = Planner::new(&job);
        let reservations = planner.reservations();
        let target = tree.join("to").join("clip.mkv");
        assert!(!reservations.lock().unwrap().contains(&target));
        planner.next().unwrap();
        assert!(reservations.lock().unwrap().contains(&target));
    }

    #[test]
    fn a_target_that_cannot_exist_is_an_error() {
        let tree = TempTree::with_entries(&["show/"]);
        directory_contains(&tree.join("show"), &tree.join("a\0b")).unwrap_err();
    }

    #[cfg(windows)]
    #[test]
    fn a_move_from_another_volume_is_not_only_a_rename() {
        let tree = TempTree::with_entries(&["clip.mkv", "to/"]);
        let share = PathBuf::from(r"\\missing-server\share\clip.mkv");
        let options = TransferOptions::default();
        let to_job = |sources: Vec<PathBuf>| TransferJob::new(Operation::Move, sources, &tree.join("to"), options);
        assert!(is_rename_only(&to_job(vec![tree.join("clip.mkv")]).unwrap()));
        assert!(!is_rename_only(
            &to_job(vec![tree.join("clip.mkv"), share.clone()]).unwrap()
        ));
        assert_eq!(volume_of(&share).as_deref(), Some(r"\\missing-server\share"));
    }

    #[test]
    fn a_missing_source_fails_without_stopping_the_rest() {
        let tree = TempTree::with_entries(&["clip.mkv"]);
        let job = job(&tree, Operation::Copy, &["gone.mkv", "clip.mkv"], "to");
        let items: Vec<_> = Planner::new(&job).collect();
        assert!(matches!(
            items.as_slice(),
            [
                PlanItem::Unplanned(FileResult {
                    outcome: FileOutcome::Failed(_),
                    ..
                }),
                PlanItem::File(_)
            ]
        ));
    }

    #[test]
    fn a_link_to_a_directory_is_not_followed() {
        let tree = TempTree::with_entries(&["real/a.txt", "show/b.txt"]);
        if tree.try_symlink("real", "show/link").is_none() {
            return;
        }
        let job = job(&tree, Operation::Copy, &["show"], "to");
        let link = if cfg!(windows) {
            format!("Failed({FOLDER_LINK_REASON:?}) show/link")
        } else {
            "file show/link -> to/show/link".to_string()
        };
        assert_eq!(
            describe(&tree, Planner::new(&job)),
            ["create to/show", "file show/b.txt -> to/show/b.txt", &link]
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_link_is_only_renamed() {
        let tree = TempTree::with_entries(&["real/a.txt", "show/b.txt", "to/show/"]);
        create_junction(&tree.join("real"), &tree.join("show/link"));
        create_junction(&tree.join("real"), &tree.join("source"));
        let failed = |source: &str| format!("Failed({FOLDER_LINK_REASON:?}) {source}");
        let plan = |operation| {
            let job = job(&tree, operation, &["show", "source"], "to");
            describe(&tree, Planner::new(&job))
        };
        assert_eq!(
            plan(Operation::Copy),
            [
                "create to/show",
                "file show/b.txt -> to/show/b.txt",
                &failed("show/link"),
                &failed("source"),
            ]
        );
        assert_eq!(
            plan(Operation::Move),
            [
                "create to/show",
                "file show/b.txt -> to/show/b.txt",
                "file show/link -> to/show/link",
                "file source -> to/source",
            ]
        );
    }

    #[test]
    fn a_copy_is_never_only_a_rename() {
        let tree = TempTree::with_entries(&["clip.mkv"]);
        assert!(!is_rename_only(&job(&tree, Operation::Copy, &["clip.mkv"], "to")));
    }
}

#[cfg(test)]
mod test_planner_properties {
    use std::collections::BTreeSet;

    use cli_tools_common::test_support::TempTree;
    use proptest::prelude::*;

    use super::*;
    use crate::options::TransferOptions;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Every file keeps its path below the source, and its directory is planned before it.
        #[test]
        fn property_targets_mirror_the_source_tree(
            paths in proptest::collection::btree_set("[a-c]{1,2}(/[d-f]{1,2}){0,3}/[x-z]{1,3}\\.txt", 1..12),
        ) {
            let tree = TempTree::new();
            for path in &paths {
                tree.file(&format!("source/{path}"));
            }
            let target = tree.join("target");
            let job = TransferJob::new(
                Operation::Copy,
                [tree.join("source")],
                &target,
                TransferOptions::default(),
            ).unwrap();
            let mut created = BTreeSet::new();
            let mut planned = BTreeSet::new();
            for item in Planner::new(&job) {
                match item {
                    PlanItem::CreateDirectory(directory) => {
                        prop_assert!(directory.target.parent() == Some(target.as_path())
                            || created.contains(directory.target.parent().unwrap()));
                        created.insert(directory.target);
                    }
                    PlanItem::File(file) => {
                        prop_assert!(created.contains(file.target.parent().unwrap()));
                        let from = file.source.strip_prefix(tree.join("source")).unwrap();
                        prop_assert_eq!(file.target.strip_prefix(target.join("source")).unwrap(), from);
                        planned.insert(from.to_string_lossy().replace('\\', "/"));
                    }
                    other => prop_assert!(false, "unexpected {:?}", other),
                }
            }
            prop_assert_eq!(planned, paths);
        }
    }
}

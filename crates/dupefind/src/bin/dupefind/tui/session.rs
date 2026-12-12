//! The duplicate groups under review and the facts the interactive view shows about them.
//!
//! Holds the per-group summaries of the sidebar and the header figures,
//! the size and modified time of every file, and the content classes of a hash comparison,
//! so the view never touches the file system while it draws.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use itertools::Itertools;
use rayon::iter::{IntoParallelIterator, ParallelIterator};

use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};
use cli_tools_media::video_info::VideoInfo;

use super::ranking::find_best_file_index_with_metadata;
use super::theme::{ThemeMode, TuiTheme};

/// Choices of the interactive view that come from the run configuration.
#[derive(Debug, Default)]
pub struct InteractiveOptions {
    /// Color scheme of the view.
    pub theme: ThemeMode,
    /// Content class of each hashed file, where files of the same class have identical contents.
    pub content_classes: HashMap<PathBuf, usize>,
    /// The run compared file contents, shown as a badge in the header.
    pub hash_mode: bool,
    /// The run read its files from the filefind index, shown as a badge in the header.
    pub index_mode: bool,
}

/// One duplicate group as the sidebar and the header show it.
#[derive(Debug, Clone)]
pub(super) struct GroupSummary {
    /// Display name of the group.
    pub(super) name: String,
    /// Number of files in the group.
    pub(super) file_count: usize,
    /// Bytes freed by keeping only the suggested file.
    pub(super) reclaimable_bytes: u64,
    /// Every file of the group has the same content.
    pub(super) identical: bool,
    /// What was decided for the group.
    pub(super) status: GroupStatus,
}

/// File system facts of one file, read once when the review starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FileFacts {
    /// File size in bytes, zero when it could not be read.
    pub(super) size: u64,
    /// Last modification time.
    pub(super) modified: Option<SystemTime>,
    /// The file is on a network path, where removal deletes instead of moving to the trash.
    pub(super) network: bool,
}

/// The files of the group under review, in display order.
pub(super) struct GroupView<'a> {
    /// Index of the group in the review.
    pub(super) index: usize,
    /// Files of the group sorted by path.
    pub(super) files: Vec<&'a DupeFileInfo>,
    /// Index of the file suggested for keeping.
    pub(super) best_index: usize,
}

/// Everything the view needs besides the state of the group under review.
pub(super) struct ReviewSession<'a> {
    /// Summaries of every group, in review order.
    pub(super) groups: Vec<GroupSummary>,
    /// Probed video metadata by path.
    pub(super) metadata: &'a HashMap<PathBuf, VideoInfo>,
    /// File system facts by path.
    pub(super) facts: HashMap<PathBuf, FileFacts>,
    /// Content class of each hashed file.
    pub(super) content_classes: &'a HashMap<PathBuf, usize>,
    /// Styles of the view.
    pub(super) theme: TuiTheme,
    /// Show the hash mode badge.
    pub(super) hash_mode: bool,
    /// Show the index mode badge.
    pub(super) index_mode: bool,
}

/// What was decided for a duplicate group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupStatus {
    Pending,
    Kept,
    Renamed,
    Skipped,
}

impl<'a> GroupView<'a> {
    /// The files of `group` sorted by path, with the suggested keeper.
    pub(super) fn new(index: usize, group: &'a DuplicateGroup, metadata: &HashMap<PathBuf, VideoInfo>) -> Self {
        let files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();
        let best_index = find_best_file_index_with_metadata(&files, metadata);
        Self {
            index,
            files,
            best_index,
        }
    }
}

impl<'a> ReviewSession<'a> {
    /// Session for `duplicates`, reading the facts of every file from the file system.
    pub(super) fn new(
        duplicates: &[DuplicateGroup],
        metadata: &'a HashMap<PathBuf, VideoInfo>,
        options: &'a InteractiveOptions,
        theme: TuiTheme,
    ) -> Self {
        let paths: Vec<&Path> = duplicates
            .iter()
            .flat_map(|group| group.files.iter().map(|file| file.path.as_path()))
            .collect();
        let facts = paths
            .into_par_iter()
            .map(|path| (path.to_path_buf(), read_facts(path)))
            .collect();
        Self::with_facts(duplicates, metadata, options, theme, facts)
    }

    /// Session for `duplicates` with the given file facts.
    pub(super) fn with_facts(
        duplicates: &[DuplicateGroup],
        metadata: &'a HashMap<PathBuf, VideoInfo>,
        options: &'a InteractiveOptions,
        theme: TuiTheme,
        facts: HashMap<PathBuf, FileFacts>,
    ) -> Self {
        let mut session = Self {
            groups: Vec::with_capacity(duplicates.len()),
            metadata,
            facts,
            content_classes: &options.content_classes,
            theme,
            hash_mode: options.hash_mode,
            index_mode: options.index_mode,
        };
        session.groups = duplicates
            .iter()
            .enumerate()
            .map(|(index, group)| session.summarize(&GroupView::new(index, group, metadata), group.display_name()))
            .collect();
        session
    }

    /// Size of a file from its probed metadata, or from the file system.
    pub(super) fn file_size(&self, path: &Path) -> u64 {
        self.metadata
            .get(path)
            .and_then(|info| info.size_bytes)
            .or_else(|| self.facts.get(path).map(|facts| facts.size))
            .unwrap_or(0)
    }

    /// File system facts of a file.
    pub(super) fn facts(&self, path: &Path) -> FileFacts {
        self.facts.get(path).copied().unwrap_or_default()
    }

    /// Whether `file` has the same content as another file of `files`.
    pub(super) fn is_identical(&self, file: &DupeFileInfo, files: &[&DupeFileInfo]) -> bool {
        self.content_classes.get(&file.path).is_some_and(|class| {
            files
                .iter()
                .any(|other| other.path != file.path && self.content_classes.get(&other.path) == Some(class))
        })
    }

    /// Number of files in all groups.
    pub(super) fn total_files(&self) -> usize {
        self.groups.iter().map(|group| group.file_count).sum()
    }

    /// Bytes freed by keeping only the suggested file of every group.
    pub(super) fn total_reclaimable(&self) -> u64 {
        self.groups.iter().map(|group| group.reclaimable_bytes).sum()
    }

    /// Number of groups with a decision.
    pub(super) fn decided_count(&self) -> usize {
        self.groups
            .iter()
            .filter(|group| group.status != GroupStatus::Pending)
            .count()
    }

    /// Record the decision for a group.
    pub(super) fn set_status(&mut self, group_index: usize, status: GroupStatus) {
        if let Some(group) = self.groups.get_mut(group_index) {
            group.status = status;
        }
    }

    /// Summary of one group.
    fn summarize(&self, view: &GroupView, name: String) -> GroupSummary {
        let total: u64 = view.files.iter().map(|file| self.file_size(&file.path)).sum();
        let kept = view
            .files
            .get(view.best_index)
            .map_or(0, |file| self.file_size(&file.path));
        let identical = view.files.len() > 1
            && view
                .files
                .iter()
                .map(|file| self.content_classes.get(&file.path))
                .all_equal_value()
                .is_ok_and(|class| class.is_some());
        GroupSummary {
            name,
            file_count: view.files.len(),
            reclaimable_bytes: total.saturating_sub(kept),
            identical,
            status: GroupStatus::Pending,
        }
    }
}

/// Content class of every file in `hash_matches`, the groups of identical files as indexes into `files`.
#[must_use]
pub fn content_classes(files: &[DupeFileInfo], hash_matches: &[Vec<usize>]) -> HashMap<PathBuf, usize> {
    hash_matches
        .iter()
        .enumerate()
        .flat_map(|(class, indexes)| {
            indexes
                .iter()
                .filter_map(move |&index| files.get(index).map(|file| (file.path.clone(), class)))
        })
        .collect()
}

/// Size, modified time, and network location of a file.
fn read_facts(path: &Path) -> FileFacts {
    let metadata = std::fs::metadata(path).ok();
    FileFacts {
        size: metadata.as_ref().map_or(0, std::fs::Metadata::len),
        modified: metadata.and_then(|metadata| metadata.modified().ok()),
        network: cli_tools_common::is_network_path(path),
    }
}

#[cfg(test)]
mod test_review_session {
    use super::*;
    use crate::tui::test_helpers::*;
    use crate::tui::theme::ColorDepth;

    fn session<'a>(
        duplicates: &[DuplicateGroup],
        metadata: &'a HashMap<PathBuf, VideoInfo>,
        options: &'a InteractiveOptions,
        sizes: &[(&str, u64)],
    ) -> ReviewSession<'a> {
        let facts = sizes
            .iter()
            .map(|(path, size)| {
                (
                    PathBuf::from(path),
                    FileFacts {
                        size: *size,
                        ..FileFacts::default()
                    },
                )
            })
            .collect();
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::Monochrome);
        ReviewSession::with_facts(duplicates, metadata, options, theme, facts)
    }

    #[test]
    fn reclaimable_bytes_leave_out_the_suggested_file() {
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                file("/a/movie.2160p.mp4"),
                file("/b/movie.720p.mp4"),
                file("/c/movie.mp4"),
            ],
        );
        let metadata = HashMap::new();
        let options = InteractiveOptions::default();
        let sizes = [
            ("/a/movie.2160p.mp4", 900),
            ("/b/movie.720p.mp4", 300),
            ("/c/movie.mp4", 200),
        ];

        let session = session(&[group], &metadata, &options, &sizes);

        assert_eq!(session.groups[0].reclaimable_bytes, 500);
        assert_eq!(session.total_reclaimable(), 500);
        assert_eq!(session.total_files(), 3);
    }

    #[test]
    fn probed_sizes_win_over_file_system_sizes() {
        let group = DuplicateGroup::new("movie".to_string(), vec![file("/a/movie.mp4"), file("/b/movie.mp4")]);
        let mut metadata = HashMap::new();
        metadata.insert(PathBuf::from("/a/movie.mp4"), video_info(1920, 1080, "hevc"));
        let options = InteractiveOptions::default();
        let sizes = [("/a/movie.mp4", 5), ("/b/movie.mp4", 7)];

        let session = session(&[group], &metadata, &options, &sizes);

        assert_eq!(session.file_size(Path::new("/a/movie.mp4")), 1024 * 1024);
        assert_eq!(session.file_size(Path::new("/b/movie.mp4")), 7);
        assert_eq!(session.file_size(Path::new("/missing.mp4")), 0);
    }

    #[test]
    fn decisions_are_counted() {
        let groups = vec![
            DuplicateGroup::new("one".to_string(), vec![file("/a/one.mp4"), file("/b/one.mp4")]),
            DuplicateGroup::new("two".to_string(), vec![file("/a/two.mp4"), file("/b/two.mp4")]),
        ];
        let metadata = HashMap::new();
        let options = InteractiveOptions::default();
        let mut session = session(&groups, &metadata, &options, &[]);

        session.set_status(1, GroupStatus::Skipped);
        session.set_status(7, GroupStatus::Kept);

        assert_eq!(session.decided_count(), 1);
        assert_eq!(session.groups[0].status, GroupStatus::Pending);
    }
}

#[cfg(test)]
mod test_content_classes {
    use super::*;
    use crate::tui::test_helpers::*;
    use crate::tui::theme::ColorDepth;

    #[test]
    fn hash_matches_become_classes_by_path() {
        let files = vec![file("/a.mp4"), file("/b.mp4"), file("/c.mp4"), file("/d.mp4")];

        let classes = content_classes(&files, &[vec![0, 2], vec![1, 3], vec![9]]);

        assert_eq!(classes.len(), 4);
        assert_eq!(classes[Path::new("/a.mp4")], classes[Path::new("/c.mp4")]);
        assert_ne!(classes[Path::new("/a.mp4")], classes[Path::new("/b.mp4")]);
    }

    #[test]
    fn identical_files_and_groups_are_recognized() {
        let same = DuplicateGroup::new("same".to_string(), vec![file("/a/same.mp4"), file("/b/same.mp4")]);
        let mixed = DuplicateGroup::new(
            "mixed".to_string(),
            vec![file("/a/mixed.mp4"), file("/b/mixed.mp4"), file("/c/mixed.mp4")],
        );
        let all_files = vec![
            file("/a/same.mp4"),
            file("/b/same.mp4"),
            file("/a/mixed.mp4"),
            file("/b/mixed.mp4"),
        ];
        let options = InteractiveOptions {
            content_classes: content_classes(&all_files, &[vec![0, 1], vec![2, 3]]),
            hash_mode: true,
            ..InteractiveOptions::default()
        };
        let metadata = HashMap::new();
        let theme = TuiTheme::new(ThemeMode::Dark, ColorDepth::Monochrome);
        let duplicates = [same, mixed];

        let session = ReviewSession::with_facts(&duplicates, &metadata, &options, theme, HashMap::new());
        let mixed_view = GroupView::new(1, &duplicates[1], &metadata);

        assert!(session.groups[0].identical);
        assert!(!session.groups[1].identical);
        let identical: Vec<bool> = mixed_view
            .files
            .iter()
            .map(|file| session.is_identical(file, &mixed_view.files))
            .collect();
        assert_eq!(identical, [true, true, false]);
    }
}

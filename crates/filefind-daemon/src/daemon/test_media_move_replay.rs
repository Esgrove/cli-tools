//! Replays of real journal records and MFT enumerations of media drives on Windows.
//!
//! Photo folders moved out of a wrapper folder, sent to the recycle bin, copied to a second drive,
//! and video folders and files moved and renamed, checked against the index the daemon keeps.
//! The helpers that build a daemon over the captured volumes are shared with `test_teracopy_replay`.

use cli_tools_common::test_support::TempTree;
use filefind_common::types::{IndexedVolume, VolumeType};

use super::*;
use crate::test_fixtures::replay::{
    USN_PHOTO_FOLDER_COPY_IN, USN_PHOTO_FOLDER_DELETE_OUT, USN_PHOTO_FOLDER_MOVE, USN_VIDEO_MOVES,
};
use crate::test_fixtures::{MFT_ENUM_PHOTO_DRIVE, MFT_ENUM_VIDEO_DRIVE, fixture_buffers};

/// MFT reference of the root directory of every NTFS volume.
const ROOT_REFERENCE: u64 = 5;

/// Folder on the photo drive that receives the two photo folders.
const PHOTO_PARENT: u64 = 77_685;

/// Folder on the photo drive that holds the two photo folders before they move up, and is then recycled.
const PHOTO_WRAPPER: u64 = 77_686;

/// The two photo folders, each with two subfolders of photos.
const PHOTO_FOLDERS: [u64; 2] = [77_687, 77_839];

/// The recycle bin folder of the current user on the photo drive.
const RECYCLE_BIN_FOLDER: u64 = 43;

/// Video folder that moves between folders on the video drive.
const VIDEO_FOLDER: u64 = 1_616;

/// Video file that moves to another folder on the video drive and is then renamed.
const VIDEO_FILE: u64 = 1_408;

/// Nested photo folder deleted from the photo drive after it was copied to the second drive.
const SOURCE_FOLDER: u64 = 5_157;

/// Parent of the nested photo folder on the photo drive.
const SOURCE_PARENT: u64 = 5_102;

/// The copy of the nested photo folder on the second drive.
const COPY_FOLDER: u64 = 124_153;

/// Parent of the copied photo folder on the second drive.
const COPY_PARENT: u64 = 479;

/// Number of entries below the moved nested photo folder: 2 subfolders, 386 photos, and 2 videos.
const NESTED_PHOTO_ENTRIES: usize = 390;

/// The full path and kind of one entry of a captured MFT tree.
struct FixturePath {
    path: String,
    is_directory: bool,
}

/// An entry of a captured tree with its path relative to the top of the tree.
struct TreeEntry {
    reference: u64,
    relative_path: String,
    is_directory: bool,
}

/// The source side of the nested photo folder move: the folder indexed on the photo drive and its delete records.
struct PhotoFolderSource {
    folder_name: String,
    tree: Vec<TreeEntry>,
    batch: DriveUsnBatch,
}

/// The video drive after replaying its captured folder and file moves.
struct VideoReplay {
    daemon: Daemon,
    tree: HashMap<u64, FixturePath>,
    folder_start: String,
    file_start: String,
    videos: Vec<TreeEntry>,
    volume_id: i64,
}

/// Parse every record of a fixture, and the header of its last buffer.
pub(super) fn fixture_changes(name: &str) -> (Vec<UsnChange>, i64) {
    let mut changes = Vec::new();
    let mut next_usn = 0;
    for buffer in fixture_buffers(name) {
        let (parsed, next) = UsnMonitor::parse_usn_buffer(&buffer, buffer.len());
        changes.extend(parsed);
        next_usn = next;
    }
    (changes, next_usn)
}

/// Build a daemon indexing `roots` from an empty in-memory database.
pub(super) fn media_daemon(roots: &[&str]) -> Daemon {
    let mut config = Config::default();
    config.daemon.paths = roots.iter().map(|root| (*root).to_string()).collect();
    let mut daemon = Daemon::new(config, DaemonOptions::default());
    daemon.database = Some(Arc::new(Database::open_in_memory().unwrap()));
    daemon
}

/// Add an indexed volume mounted at `mount_point`.
pub(super) fn add_volume(daemon: &Daemon, serial: &str, mount_point: &str, volume_type: VolumeType) -> i64 {
    daemon
        .database
        .as_ref()
        .unwrap()
        .upsert_volume(&IndexedVolume::new(serial.into(), mount_point.into(), volume_type))
        .unwrap()
}

/// Put a directory in the path cache of `drive_letter` without indexing it.
pub(super) fn cache(daemon: &mut Daemon, drive_letter: char, reference: u64, path: &str) {
    daemon.path_cache.insert(
        DirectoryCacheKey {
            drive_letter,
            mft_reference: reference,
        },
        path.into(),
    );
}

/// Every indexed entry, sorted by path.
pub(super) fn indexed(daemon: &Daemon) -> Vec<FileEntry> {
    daemon.database.as_ref().unwrap().search_by_path("", 1_000_000).unwrap()
}

/// Resolve the full path of every entry of an MFT enumeration fixture on `drive_letter`.
fn mft_paths(name: &str, drive_letter: char) -> HashMap<u64, FixturePath> {
    let (entries, _) = fixture_changes(name);
    let by_reference: HashMap<u64, &UsnChange> = entries.iter().map(|entry| (entry.file_reference, entry)).collect();
    entries
        .iter()
        .map(|entry| {
            let mut parts = vec![entry.name.as_str()];
            let mut current = entry.parent_reference;
            while current != ROOT_REFERENCE {
                let parent = by_reference[&current];
                parts.push(parent.name.as_str());
                current = parent.parent_reference;
            }
            parts.reverse();
            let fixture_path = FixturePath {
                path: format!("{drive_letter}:\\{}", parts.join("\\")),
                is_directory: entry.is_directory,
            };
            (entry.file_reference, fixture_path)
        })
        .collect()
}

/// The entries below `top` in a resolved MFT tree, sorted by relative path.
fn below(paths: &HashMap<u64, FixturePath>, top: u64) -> Vec<TreeEntry> {
    let prefix = format!("{}\\", paths[&top].path);
    let mut entries: Vec<TreeEntry> = paths
        .iter()
        .filter_map(|(&reference, fixture_path)| {
            fixture_path.path.strip_prefix(&prefix).map(|relative_path| TreeEntry {
                reference,
                relative_path: relative_path.to_string(),
                is_directory: fixture_path.is_directory,
            })
        })
        .collect();
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    entries
}

/// The entries below `top` in a journal fixture, built from the first record of each reference.
fn journal_tree(changes: &[UsnChange], top: u64) -> Vec<TreeEntry> {
    let mut first_records: HashMap<u64, &UsnChange> = HashMap::new();
    for change in changes {
        first_records.entry(change.file_reference).or_insert(change);
    }
    let mut entries: Vec<TreeEntry> = first_records
        .iter()
        .filter(|(reference, _)| **reference != top)
        .filter_map(|(&reference, change)| {
            let mut parts = vec![change.name.as_str()];
            let mut current = change.parent_reference;
            while current != top {
                let parent = first_records.get(&current)?;
                parts.push(parent.name.as_str());
                current = parent.parent_reference;
            }
            parts.reverse();
            Some(TreeEntry {
                reference,
                relative_path: parts.join("\\"),
                is_directory: change.is_directory,
            })
        })
        .collect();
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    entries
}

/// The name a journal fixture records for `reference`.
fn recorded_name(changes: &[UsnChange], reference: u64) -> String {
    changes
        .iter()
        .find(|change| change.file_reference == reference)
        .unwrap()
        .name
        .clone()
}

/// Index one entry, and put an indexed directory with a reference in the path cache of `drive_letter`.
fn index(daemon: &mut Daemon, volume_id: i64, drive_letter: char, path: &str, entry: &TreeEntry) {
    let name = path.rsplit('\\').next().unwrap().to_string();
    let mut file = FileEntry::new(volume_id, name, path.into(), entry.is_directory);
    file.mft_reference = Some(entry.reference);
    daemon.database.as_ref().unwrap().insert_file(&file).unwrap();
    if entry.is_directory {
        cache(daemon, drive_letter, entry.reference, path);
    }
}

/// Index a captured tree below `top_path`, with `top` as the directory at `top_path`.
fn index_tree(daemon: &mut Daemon, volume_id: i64, drive_letter: char, top_path: &str, top: u64, tree: &[TreeEntry]) {
    let top_entry = TreeEntry {
        reference: top,
        relative_path: String::new(),
        is_directory: true,
    };
    index(daemon, volume_id, drive_letter, top_path, &top_entry);
    for entry in tree {
        index(
            daemon,
            volume_id,
            drive_letter,
            &format!("{top_path}\\{}", entry.relative_path),
            entry,
        );
    }
}

/// Create a captured tree on disk below `top` in `tree_root`, and return the full path of `top`.
fn create_tree(tree_root: &TempTree, top: &str, tree: &[TreeEntry]) -> String {
    let top_path = tree_root.dir(top);
    for entry in tree {
        let relative = format!("{top}\\{}", entry.relative_path);
        if entry.is_directory {
            tree_root.dir(&relative);
        } else {
            tree_root.file(&relative);
        }
    }
    top_path.to_string_lossy().into_owned()
}

/// The indexed entries strictly below `directory`.
fn indexed_below<'a>(entries: &'a [FileEntry], directory: &str) -> Vec<&'a FileEntry> {
    let prefix = format!("{directory}\\");
    entries
        .iter()
        .filter(|entry| entry.full_path.starts_with(&prefix))
        .collect()
}

/// Queue watcher events for the next [`Daemon::process_watcher_events`] call.
fn queue_watcher_events(daemon: &mut Daemon, events: Vec<FileChangeEvent>) {
    let (sender, receiver) = mpsc::channel(events.len().max(1));
    for event in events {
        sender.try_send(event).unwrap();
    }
    daemon.watcher_receiver = Some(receiver);
}

/// The watcher events of copying a captured tree to `top_path`, the folder first and then its contents.
fn created_events(top_path: &str, tree: &[TreeEntry]) -> Vec<FileChangeEvent> {
    std::iter::once(FileChangeEvent::Created(PathBuf::from(top_path)))
        .chain(
            tree.iter()
                .map(|entry| FileChangeEvent::Created(PathBuf::from(format!("{top_path}\\{}", entry.relative_path)))),
        )
        .collect()
}

/// The watcher events of deleting a captured tree at `top_path`, its contents first and then the folder.
fn deleted_events(top_path: &str, tree: &[TreeEntry]) -> Vec<FileChangeEvent> {
    tree.iter()
        .rev()
        .map(|entry| FileChangeEvent::Deleted(PathBuf::from(format!("{top_path}\\{}", entry.relative_path))))
        .chain(std::iter::once(FileChangeEvent::Deleted(PathBuf::from(top_path))))
        .collect()
}

/// Load the captured deletion of the nested photo folder from the photo drive.
fn photo_folder_source() -> PhotoFolderSource {
    let (changes, next_usn) = fixture_changes(USN_PHOTO_FOLDER_DELETE_OUT);
    let tree = journal_tree(&changes, SOURCE_FOLDER);
    assert_eq!(tree.len(), NESTED_PHOTO_ENTRIES);
    PhotoFolderSource {
        folder_name: recorded_name(&changes, SOURCE_FOLDER),
        tree,
        batch: DriveUsnBatch {
            drive_letter: 'G',
            changes,
            next_usn,
        },
    }
}

/// Index the nested photo folder below `parent` on the photo drive.
fn index_photo_folder_source(daemon: &mut Daemon, source: &PhotoFolderSource, parent: &str) -> String {
    let volume_id = add_volume(daemon, "PHOTO-DRIVE", "G:", VolumeType::Ntfs);
    cache(daemon, 'G', SOURCE_PARENT, parent);
    let folder = format!("{parent}\\{}", source.folder_name);
    index_tree(daemon, volume_id, 'G', &folder, SOURCE_FOLDER, &source.tree);
    folder
}

/// Assert that exactly the captured tree is indexed at `top_path` on `volume_id`.
fn assert_tree_indexed(daemon: &Daemon, top_path: &str, tree: &[TreeEntry], volume_id: i64) {
    let entries = indexed(daemon);
    let below_top = indexed_below(&entries, top_path);
    assert_eq!(below_top.len(), tree.len(), "entries below {top_path}");
    for entry in tree {
        let path = format!("{top_path}\\{}", entry.relative_path);
        let found = below_top
            .iter()
            .find(|indexed_entry| indexed_entry.full_path == path)
            .unwrap_or_else(|| panic!("{path} is not indexed"));
        assert_eq!(found.is_directory, entry.is_directory, "{path}");
        assert_eq!(found.volume_id, volume_id, "{path}");
    }
}

#[test]
fn photo_folders_moved_out_of_a_recycled_wrapper_keep_their_nested_photos() {
    replay_photo_folders_moved_out_of_a_recycled_wrapper("G:\\Data", |_| true);
}

#[test]
fn recycled_wrapper_leaves_the_index_of_a_whole_drive() {
    // Before the recycle bin is emptied, the wrapper sits in the recycle bin inside the indexed drive root.
    replay_photo_folders_moved_out_of_a_recycled_wrapper("G:", |change| {
        !(change.file_reference == PHOTO_WRAPPER && change.is_delete())
    });
}

/// Replay the photo folders moving up out of a wrapper folder that is then recycled, with `root` indexed.
///
/// Only the captured records that `keep` accepts are replayed.
fn replay_photo_folders_moved_out_of_a_recycled_wrapper(root: &str, keep: impl Fn(&UsnChange) -> bool) {
    let tree = mft_paths(MFT_ENUM_PHOTO_DRIVE, 'G');
    let (mut changes, next_usn) = fixture_changes(USN_PHOTO_FOLDER_MOVE);
    changes.retain(|change| keep(change));
    let parent = tree[&PHOTO_PARENT].path.clone();
    let wrapper = format!("{parent}\\{}", recorded_name(&changes, PHOTO_WRAPPER));
    let mut daemon = media_daemon(&[root]);
    let volume_id = add_volume(&daemon, "PHOTO-DRIVE", "G:", VolumeType::Ntfs);
    cache(&mut daemon, 'G', PHOTO_PARENT, &parent);
    cache(&mut daemon, 'G', RECYCLE_BIN_FOLDER, &tree[&RECYCLE_BIN_FOLDER].path);
    index_tree(&mut daemon, volume_id, 'G', &wrapper, PHOTO_WRAPPER, &[]);
    for folder in PHOTO_FOLDERS {
        let folder_name = tree[&folder].path.rsplit('\\').next().unwrap();
        index_tree(
            &mut daemon,
            volume_id,
            'G',
            &format!("{wrapper}\\{folder_name}"),
            folder,
            &below(&tree, folder),
        );
    }

    let batch = DriveUsnBatch {
        drive_letter: 'G',
        changes,
        next_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![batch], false),
        "replay requested a rescan"
    );

    let entries = indexed(&daemon);
    assert_eq!(
        indexed_below(&entries, &wrapper),
        [] as [&filefind_common::FileEntry; 0]
    );
    assert!(entries.iter().all(|entry| !entry.full_path.contains("$RECYCLE.BIN")));
    for folder in PHOTO_FOLDERS {
        let folder_tree = below(&tree, folder);
        assert_eq!(folder_tree.len(), 147);
        assert_tree_indexed(&daemon, &tree[&folder].path, &folder_tree, volume_id);
        for entry in &folder_tree {
            let path = format!("{}\\{}", tree[&folder].path, entry.relative_path);
            let moved = daemon
                .database
                .as_ref()
                .unwrap()
                .get_file_by_path(&path)
                .unwrap()
                .unwrap();
            assert_eq!(moved.mft_reference, Some(entry.reference), "{path}");
        }
    }
    assert_eq!(entries.len(), 2 * 148);
    assert_eq!(
        daemon.database.as_ref().unwrap().get_volume_last_usn('G').unwrap(),
        Some(next_usn)
    );
}

/// Index the video folder and the video file where the journal first finds them, and replay their moves.
fn replay_video_moves() -> VideoReplay {
    let tree = mft_paths(MFT_ENUM_VIDEO_DRIVE, 'M');
    let (changes, next_usn) = fixture_changes(USN_VIDEO_MOVES);
    let first_move = |reference: u64| {
        let change = changes
            .iter()
            .find(|change| change.file_reference == reference && change.is_rename_old())
            .unwrap();
        format!("{}\\{}", tree[&change.parent_reference].path, change.name)
    };
    let folder_start = first_move(VIDEO_FOLDER);
    let file_start = first_move(VIDEO_FILE);
    let mut daemon = media_daemon(&["M:"]);
    let volume_id = add_volume(&daemon, "VIDEO-DRIVE", "M:", VolumeType::Ntfs);
    for (&reference, fixture_path) in &tree {
        if fixture_path.is_directory && reference != VIDEO_FOLDER {
            cache(&mut daemon, 'M', reference, &fixture_path.path);
        }
    }
    let videos = below(&tree, VIDEO_FOLDER);
    assert_eq!(videos.len(), 85);
    index_tree(&mut daemon, volume_id, 'M', &folder_start, VIDEO_FOLDER, &videos);
    let file_entry = TreeEntry {
        reference: VIDEO_FILE,
        relative_path: String::new(),
        is_directory: false,
    };
    index(&mut daemon, volume_id, 'M', &file_start, &file_entry);

    let batch = DriveUsnBatch {
        drive_letter: 'M',
        changes,
        next_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![batch], false),
        "replay requested a rescan"
    );
    VideoReplay {
        daemon,
        tree,
        folder_start,
        file_start,
        videos,
        volume_id,
    }
}

#[test]
fn video_folder_moved_back_and_forth_between_folders_keeps_its_videos() {
    let replay = replay_video_moves();
    let folder = &replay.tree[&VIDEO_FOLDER].path;
    assert_tree_indexed(&replay.daemon, folder, &replay.videos, replay.volume_id);
    let entries = indexed(&replay.daemon);
    assert_eq!(
        indexed_below(&entries, &replay.folder_start),
        [] as [&filefind_common::FileEntry; 0]
    );
    for video in &replay.videos {
        let path = format!("{folder}\\{}", video.relative_path);
        let moved = replay
            .daemon
            .database
            .as_ref()
            .unwrap()
            .get_file_by_path(&path)
            .unwrap()
            .unwrap();
        assert_eq!(moved.mft_reference, Some(video.reference), "{path}");
    }
}

#[test]
fn video_file_moved_to_another_folder_and_renamed_twice_ends_at_its_final_name() {
    let replay = replay_video_moves();
    let entries = indexed(&replay.daemon);
    assert_eq!(entries.len(), 1 + 85 + 1);
    let video = replay
        .daemon
        .database
        .as_ref()
        .unwrap()
        .get_file_by_path(&replay.tree[&VIDEO_FILE].path)
        .unwrap()
        .unwrap();
    assert_eq!(video.mft_reference, Some(VIDEO_FILE));
    assert!(entries.iter().all(|entry| entry.full_path != replay.file_start));
}

#[test]
fn nested_photo_folder_moved_to_another_local_drive_is_indexed_on_the_destination_only() {
    let source = photo_folder_source();
    let (copied, copy_usn) = fixture_changes(USN_PHOTO_FOLDER_COPY_IN);
    let copy_tree = journal_tree(&copied, COPY_FOLDER);
    assert_eq!(copy_tree.len(), NESTED_PHOTO_ENTRIES);
    let destination = TempTree::new();
    let destination_parent = destination.dir("Photos").to_string_lossy().into_owned();
    let destination_drive = destination_parent.chars().next().unwrap().to_ascii_uppercase();
    assert_ne!(destination_drive, 'G');
    let destination_folder = create_tree(
        &destination,
        &format!("Photos\\{}", recorded_name(&copied, COPY_FOLDER)),
        &copy_tree,
    );
    let mut daemon = media_daemon(&["G:\\Data", &destination_parent]);
    let source_folder = index_photo_folder_source(&mut daemon, &source, "G:\\Data\\Albums");
    let destination_volume = add_volume(
        &daemon,
        "SECOND-DRIVE",
        &format!("{destination_drive}:"),
        VolumeType::Ntfs,
    );
    cache(&mut daemon, destination_drive, COPY_PARENT, &destination_parent);

    let copy_batch = DriveUsnBatch {
        drive_letter: destination_drive,
        changes: copied,
        next_usn: copy_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![copy_batch], false),
        "copy replay requested a rescan"
    );
    assert_tree_indexed(&daemon, &destination_folder, &copy_tree, destination_volume);
    assert_eq!(
        indexed_below(&indexed(&daemon), &source_folder).len(),
        NESTED_PHOTO_ENTRIES
    );

    assert!(
        !daemon.apply_usn_batches(vec![source.batch], false),
        "delete replay requested a rescan"
    );
    let entries = indexed(&daemon);
    assert!(entries.iter().all(|entry| !entry.full_path.starts_with("G:")));
    assert_eq!(entries.len(), 1 + NESTED_PHOTO_ENTRIES);
    assert_tree_indexed(&daemon, &destination_folder, &copy_tree, destination_volume);
}

#[test]
fn nested_photo_folder_moved_from_a_local_drive_to_a_network_share() {
    let source = photo_folder_source();
    let share = TempTree::new();
    let share_root = share.path().to_string_lossy().into_owned();
    let destination_folder = create_tree(&share, &format!("Photos\\{}", source.folder_name), &source.tree);
    let mut daemon = media_daemon(&["G:\\Data", &share_root]);
    index_photo_folder_source(&mut daemon, &source, "G:\\Data\\Albums");
    let share_volume = add_volume(&daemon, "NAS-SHARE", &share_root, VolumeType::Network);

    queue_watcher_events(&mut daemon, created_events(&destination_folder, &source.tree));
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");
    assert!(
        !daemon.apply_usn_batches(vec![source.batch], false),
        "delete replay requested a rescan"
    );

    let entries = indexed(&daemon);
    assert!(entries.iter().all(|entry| !entry.full_path.starts_with("G:")));
    assert_tree_indexed(&daemon, &destination_folder, &source.tree, share_volume);
}

/// Move the nested photo folder from a network share indexed at `share_root` to a local drive.
fn move_photo_folder_from_share_to_local_drive(share_root: &str) {
    let (copied, copy_usn) = fixture_changes(USN_PHOTO_FOLDER_COPY_IN);
    let copy_tree = journal_tree(&copied, COPY_FOLDER);
    let folder_name = recorded_name(&copied, COPY_FOLDER);
    let destination = TempTree::new();
    let destination_parent = destination.dir("Photos").to_string_lossy().into_owned();
    let destination_drive = destination_parent.chars().next().unwrap().to_ascii_uppercase();
    let destination_folder = create_tree(&destination, &format!("Photos\\{folder_name}"), &copy_tree);
    let mut daemon = media_daemon(&[share_root, &destination_parent]);
    let share_volume = add_volume(&daemon, "NAS-SHARE", share_root, VolumeType::Network);
    let share_folder = format!("{share_root}\\Photos\\{folder_name}");
    let mut share_file = FileEntry::new(share_volume, folder_name, share_folder.clone(), true);
    share_file.mft_reference = None;
    daemon.database.as_ref().unwrap().insert_file(&share_file).unwrap();
    for entry in &copy_tree {
        let path = format!("{share_folder}\\{}", entry.relative_path);
        let name = path.rsplit('\\').next().unwrap().to_string();
        daemon
            .database
            .as_ref()
            .unwrap()
            .insert_file(&FileEntry::new(share_volume, name, path, entry.is_directory))
            .unwrap();
    }
    let destination_volume = add_volume(
        &daemon,
        "LOCAL-DRIVE",
        &format!("{destination_drive}:"),
        VolumeType::Ntfs,
    );
    cache(&mut daemon, destination_drive, COPY_PARENT, &destination_parent);

    let copy_batch = DriveUsnBatch {
        drive_letter: destination_drive,
        changes: copied,
        next_usn: copy_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![copy_batch], false),
        "copy replay requested a rescan"
    );
    queue_watcher_events(&mut daemon, deleted_events(&share_folder, &copy_tree));
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");

    let entries = indexed(&daemon);
    assert!(entries.iter().all(|entry| !entry.full_path.starts_with(share_root)));
    assert_tree_indexed(&daemon, &destination_folder, &copy_tree, destination_volume);
}

#[test]
fn nested_photo_folder_moved_from_a_mapped_network_drive_to_a_local_drive() {
    move_photo_folder_from_share_to_local_drive("X:");
}

#[test]
fn nested_photo_folder_moved_from_a_unc_network_share_to_a_local_drive() {
    move_photo_folder_from_share_to_local_drive("\\\\192.168.1.106\\Home");
}

/// Move a photo folder between two folders of the network share indexed at `share_root`.
fn move_photo_folder_within_share(share_root: &str) {
    let tree = mft_paths(MFT_ENUM_PHOTO_DRIVE, 'G');
    let folder = PHOTO_FOLDERS[0];
    let folder_tree = below(&tree, folder);
    let folder_name = tree[&folder].path.rsplit('\\').next().unwrap();
    let mut daemon = media_daemon(&[share_root]);
    let share_volume = add_volume(&daemon, "NAS-SHARE", share_root, VolumeType::Network);
    let from = format!("{share_root}\\Inbox\\{folder_name}");
    let to = format!("{share_root}\\Albums\\2024\\{folder_name}");
    index_tree(&mut daemon, share_volume, 'X', &from, folder, &folder_tree);

    queue_watcher_events(
        &mut daemon,
        vec![FileChangeEvent::Renamed {
            from: PathBuf::from(&from),
            to: PathBuf::from(&to),
        }],
    );
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");

    let entries = indexed(&daemon);
    assert_eq!(indexed_below(&entries, &from), [] as [&filefind_common::FileEntry; 0]);
    assert_tree_indexed(&daemon, &to, &folder_tree, share_volume);
}

#[test]
fn photo_folder_moved_within_a_mapped_network_drive() {
    move_photo_folder_within_share("X:");
}

#[test]
fn photo_folder_moved_within_a_unc_network_share() {
    move_photo_folder_within_share("\\\\192.168.1.106\\Home");
}

#[test]
fn video_file_moved_within_a_network_share() {
    let tree = mft_paths(MFT_ENUM_VIDEO_DRIVE, 'M');
    let video_name = tree[&VIDEO_FILE].path.rsplit('\\').next().unwrap().to_string();
    let share = TempTree::new();
    let share_root = share.path().to_string_lossy().into_owned();
    share.dir("Inbox");
    let to = share.file(&format!("Movies\\{video_name}"));
    let from = format!("{share_root}\\Inbox\\{video_name}");
    let mut daemon = media_daemon(&[&share_root]);
    let share_volume = add_volume(&daemon, "NAS-SHARE", &share_root, VolumeType::Network);
    daemon
        .database
        .as_ref()
        .unwrap()
        .insert_file(&FileEntry::new(share_volume, video_name, from.clone(), false))
        .unwrap();

    queue_watcher_events(
        &mut daemon,
        vec![FileChangeEvent::Renamed {
            from: PathBuf::from(&from),
            to: to.clone(),
        }],
    );
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");

    let paths: Vec<String> = indexed(&daemon).into_iter().map(|entry| entry.full_path).collect();
    assert_eq!(paths, [to.to_string_lossy().into_owned()]);
}

#[test]
fn nested_photo_folder_moved_between_network_shares() {
    let source = photo_folder_source();
    let target_share = TempTree::new();
    let target_root = target_share.path().to_string_lossy().into_owned();
    let destination_folder = create_tree(&target_share, &format!("DATA\\{}", source.folder_name), &source.tree);
    let source_root = "X:";
    let mut daemon = media_daemon(&[source_root, &target_root]);
    let source_volume = add_volume(&daemon, "HOME-SHARE", source_root, VolumeType::Network);
    let target_volume = add_volume(&daemon, "NAS-SHARE", &target_root, VolumeType::Network);
    let source_folder = format!("{source_root}\\Photos\\{}", source.folder_name);
    index_tree(
        &mut daemon,
        source_volume,
        'X',
        &source_folder,
        SOURCE_FOLDER,
        &source.tree,
    );

    let mut events = created_events(&destination_folder, &source.tree);
    events.extend(deleted_events(&source_folder, &source.tree));
    queue_watcher_events(&mut daemon, events);
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");

    let entries = indexed(&daemon);
    assert!(entries.iter().all(|entry| !entry.full_path.starts_with(source_root)));
    assert_tree_indexed(&daemon, &destination_folder, &source.tree, target_volume);
}

#[test]
fn photo_created_in_a_walked_subfolder_of_a_copied_folder_is_indexed() {
    let destination = TempTree::new();
    let photos = destination.dir("Photos").to_string_lossy().into_owned();
    let drive_letter = photos.chars().next().unwrap().to_ascii_uppercase();
    let trip = destination.dir(r"Photos\Trip");
    let day = destination.dir(r"Photos\Trip\Day 1");
    destination.file(r"Photos\Trip\Day 1\beach.jpg");
    let mut daemon = media_daemon(&[&photos]);
    let volume_id = add_volume(&daemon, "LOCAL-DRIVE", &format!("{drive_letter}:"), VolumeType::Ntfs);
    cache(&mut daemon, drive_letter, COPY_PARENT, &photos);
    let reference = |path: &Path| cli_tools_common::file_reference(path).unwrap();
    let record = |file_reference: u64, parent_reference: u64, name: &str, is_directory: bool| UsnChange {
        usn: 1,
        file_reference,
        parent_reference,
        name: name.into(),
        reason: 0x8000_0100,
        attributes: if is_directory { 0x10 } else { 0x20 },
        is_directory,
    };

    let copy = DriveUsnBatch {
        drive_letter,
        changes: vec![record(reference(&trip), COPY_PARENT, "Trip", true)],
        next_usn: 2,
    };
    assert!(
        !daemon.apply_usn_batches(vec![copy], false),
        "copy replay requested a rescan"
    );
    let hike = destination.file(r"Photos\Trip\Day 1\hike.jpg");
    let later = DriveUsnBatch {
        drive_letter,
        changes: vec![record(reference(&hike), reference(&day), "hike.jpg", false)],
        next_usn: 3,
    };
    assert!(
        !daemon.apply_usn_batches(vec![later], false),
        "create replay requested a rescan"
    );

    let indexed_hike = daemon
        .database
        .as_ref()
        .unwrap()
        .get_file_by_path(&hike.to_string_lossy())
        .unwrap()
        .unwrap_or_else(|| panic!("{} is not indexed", hike.display()));
    assert_eq!(indexed_hike.volume_id, volume_id);
    assert_eq!(indexed_hike.mft_reference, Some(reference(&hike)));
}

#[test]
fn photo_folder_restored_from_the_recycle_bin_is_indexed_without_a_rescan() {
    let drive = TempTree::new();
    let data = drive.dir("Data").to_string_lossy().into_owned();
    let recycle_bin = drive.dir("Recycle").to_string_lossy().into_owned();
    let drive_letter = data.chars().next().unwrap().to_ascii_uppercase();
    let trip = drive.dir(r"Data\Trip");
    let beach = drive.file(r"Data\Trip\Day 1\beach.jpg");
    let trip_reference = cli_tools_common::file_reference(&trip).unwrap();
    let mut daemon = media_daemon(&[&data]);
    let volume_id = add_volume(&daemon, "PHOTO-DRIVE", &format!("{drive_letter}:"), VolumeType::Ntfs);
    cache(&mut daemon, drive_letter, PHOTO_PARENT, &data);
    cache(&mut daemon, drive_letter, RECYCLE_BIN_FOLDER, &recycle_bin);
    let rename = |parent_reference: u64, name: &str, reason: u32| UsnChange {
        usn: 1,
        file_reference: trip_reference,
        parent_reference,
        name: name.into(),
        reason,
        attributes: 0x10,
        is_directory: true,
    };

    let recycled = DriveUsnBatch {
        drive_letter,
        changes: vec![
            rename(PHOTO_PARENT, "Trip", 0x0000_1000),
            rename(RECYCLE_BIN_FOLDER, "$RX4Q2ZB", 0x0000_2000),
        ],
        next_usn: 2,
    };
    assert!(
        !daemon.apply_usn_batches(vec![recycled], false),
        "recycling requested a rescan"
    );
    let restored = DriveUsnBatch {
        drive_letter,
        changes: vec![
            rename(RECYCLE_BIN_FOLDER, "$RX4Q2ZB", 0x0000_1000),
            rename(PHOTO_PARENT, "Trip", 0x0000_2000),
            rename(PHOTO_PARENT, "Trip", 0x8000_2000),
        ],
        next_usn: 3,
    };
    assert!(
        !daemon.apply_usn_batches(vec![restored], false),
        "restoring requested a rescan"
    );

    let database = daemon.database.as_ref().unwrap();
    for path in [&trip, &beach] {
        let entry = database
            .get_file_by_path(&path.to_string_lossy())
            .unwrap()
            .unwrap_or_else(|| panic!("{} is not indexed", path.display()));
        assert_eq!(entry.volume_id, volume_id);
    }
}

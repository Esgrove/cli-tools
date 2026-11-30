//! Replays of `TeraCopy` moves and in-place renames of videos between drives and a Samba share on Windows.
//!
//! The journal records of the NTFS drives and the watcher events of the share are replayed together,
//! and the index must follow every moved and renamed video.

use std::collections::{BTreeMap, BTreeSet};

use cli_tools_common::test_support::TempTree;
use filefind_common::types::VolumeType;

use super::test_media_move_replay::{add_volume, cache, fixture_changes, indexed, media_daemon};
use super::*;
use crate::test_fixtures::replay::{
    CapturedWatcherEvent, USN_VIDEO_RENAMES, USN_VIDEOS_MOVED_FROM_S, USN_VIDEOS_MOVED_TO_G, USN_VIDEOS_MOVED_TO_Z,
    WATCH_RENAMES, WATCH_VIDEOS_MOVED_FROM_S, fixture_watcher_events,
};
use crate::watcher::replay_captured_events;

/// Indexed root on the second drive, standing in for its real folders.
const SECOND_DRIVE_ROOT: &str = "S:\\Videos";

/// Root of the Samba share in the captured watcher events.
const SHARE_ROOT: &str = "Z:\\DATA";

/// Where a file of a journal fixture is at one point: its name, its parent, and whether it is deleted there.
#[derive(Debug, Clone)]
struct JournalPlace {
    name: String,
    parent_reference: u64,
    deleted: bool,
}

/// The first and the last place of every file in a journal fixture.
struct JournalStates {
    first: BTreeMap<u64, JournalPlace>,
    last: BTreeMap<u64, JournalPlace>,
}

/// The videos a watcher fixture finds below the share root before its first event and after its last,
/// and the folders holding them before the first event, with paths relative to the root.
struct WatchedFiles {
    folders_before: BTreeSet<String>,
    before: BTreeSet<String>,
    after: BTreeSet<String>,
}

/// A folder renamed during a watcher fixture, which moves every path below it.
struct FolderRename {
    from: String,
    to: String,
}

/// Follow every file of a journal fixture from its first record to its last.
fn journal_states(changes: &[UsnChange]) -> JournalStates {
    let mut first = BTreeMap::new();
    let mut last = BTreeMap::new();
    for change in changes {
        let place = JournalPlace {
            name: change.name.clone(),
            parent_reference: change.parent_reference,
            deleted: change.is_delete(),
        };
        first.entry(change.file_reference).or_insert_with(|| place.clone());
        last.insert(change.file_reference, place);
    }
    JournalStates { first, last }
}

/// The path of a file on the second drive, inside a folder named after its parent reference.
fn second_drive_path(place: &JournalPlace) -> String {
    format!("{SECOND_DRIVE_ROOT}\\{}\\{}", place.parent_reference, place.name)
}

/// Index every file of a second drive journal fixture where its first record finds it.
fn index_second_drive(daemon: &mut Daemon, states: &JournalStates) {
    let volume_id = add_volume(daemon, "SECOND-DRIVE", "S:", VolumeType::Ntfs);
    for (&reference, place) in &states.first {
        cache(
            daemon,
            'S',
            place.parent_reference,
            &format!("{SECOND_DRIVE_ROOT}\\{}", place.parent_reference),
        );
        let mut entry = FileEntry::new(volume_id, place.name.clone(), second_drive_path(place), false);
        entry.mft_reference = Some(reference);
        daemon.database.as_ref().unwrap().insert_file(&entry).unwrap();
    }
}

/// The paths below `root`, relative to it, of the indexed entries that are not directories.
fn indexed_files_below(daemon: &Daemon, root: &str) -> BTreeSet<String> {
    let prefix = format!("{root}\\");
    indexed(daemon)
        .into_iter()
        .filter(|entry| !entry.is_directory)
        .filter_map(|entry| entry.full_path.strip_prefix(&prefix).map(str::to_string))
        .collect()
}

/// Assert that no file of a second drive journal fixture is indexed where its first record found it.
///
/// NTFS reuses the MFT record of a moved file right away, so a reference can name a new file afterwards.
fn assert_moved_away(daemon: &Daemon, states: &JournalStates) {
    for place in states.first.values() {
        let path = second_drive_path(place);
        assert!(
            daemon
                .database
                .as_ref()
                .unwrap()
                .get_file_by_path(&path)
                .unwrap()
                .is_none(),
            "{path} is still indexed after it was moved away"
        );
    }
}

/// Whether a watcher fixture path names a video.
fn is_video(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| extension == "mp4")
}

/// Map `path` back through the folder renames seen so far to where it was before the first event.
fn path_before_renames(path: &str, renames: &[FolderRename]) -> String {
    renames.iter().rev().fold(path.to_string(), |current, rename| {
        current
            .strip_prefix(&format!("{}\\", rename.to))
            .map_or_else(|| current.clone(), |rest| format!("{}\\{rest}", rename.from))
    })
}

/// Follow the files of a watcher fixture through its creates, removes, and renames of files and folders.
///
/// A path seen first in a remove, a rename, or a modification existed before the first event,
/// below the names its folders had then.
fn watched_files(events: &[CapturedWatcherEvent]) -> WatchedFiles {
    let relative = |path: &str| path.strip_prefix(&format!("{SHARE_ROOT}\\")).map(str::to_string);
    let mut seen = BTreeSet::new();
    let mut before = BTreeSet::new();
    let mut present = BTreeSet::new();
    let mut folder_renames: Vec<FolderRename> = Vec::new();
    let mut rename_source: Option<String> = None;
    for event in events {
        for path in event.paths.iter().filter_map(|path| relative(path)) {
            let first_sight = seen.insert(path.clone());
            if first_sight && event.kind != "create" && event.kind != "rename-to" && is_video(&path) {
                before.insert(path_before_renames(&path, &folder_renames));
                present.insert(path.clone());
            }
            match event.kind.as_str() {
                "create" => {
                    present.insert(path);
                }
                "remove" => {
                    present.remove(&path);
                }
                "rename-from" => rename_source = Some(path),
                "rename-to" => {
                    let Some(source) = rename_source.take() else {
                        continue;
                    };
                    if is_video(&source) {
                        present.remove(&source);
                        present.insert(path);
                    } else {
                        let prefix = format!("{source}\\");
                        let moved: Vec<String> = present
                            .iter()
                            .filter(|item| item.starts_with(&prefix))
                            .cloned()
                            .collect();
                        for item in moved {
                            present.remove(&item);
                            let rest = item.strip_prefix(&prefix).unwrap_or_default();
                            present.insert(format!("{path}\\{rest}"));
                        }
                        folder_renames.push(FolderRename { from: source, to: path });
                    }
                }
                _ => {}
            }
        }
    }
    let folders_before = before
        .iter()
        .flat_map(|path| {
            let components: Vec<&str> = path.split('\\').collect();
            (1..components.len())
                .map(|depth| components[..depth].join("\\"))
                .collect::<Vec<_>>()
        })
        .collect();
    WatchedFiles {
        folders_before,
        before,
        after: present.into_iter().filter(|path| is_video(path)).collect(),
    }
}

/// Replay watcher events through the watcher debouncer into the daemon, with the share root at `share`.
fn replay_watcher_events(daemon: &mut Daemon, events: &[CapturedWatcherEvent], share: &str) {
    let scope = daemon.scope.clone();
    let changes = replay_captured_events(
        events,
        &scope,
        Duration::from_millis(DEFAULT_WATCHER_DEBOUNCE_MS),
        |path| PathBuf::from(path.replacen(SHARE_ROOT, share, 1)),
    );
    let (sender, receiver) = mpsc::channel(changes.len().max(1));
    for change in changes {
        sender.try_send(change).unwrap();
    }
    daemon.watcher_receiver = Some(receiver);
    assert!(!daemon.process_watcher_events(), "watcher replay requested a rescan");
}

#[test]
fn videos_moved_between_local_drives_with_teracopy_are_indexed_where_they_end_up() {
    let (deleted, delete_usn) = fixture_changes(USN_VIDEOS_MOVED_TO_G);
    let (copied, copy_usn) = fixture_changes(USN_VIDEOS_MOVED_FROM_S);
    let source = journal_states(&deleted);
    let target = journal_states(&copied);
    let drive = TempTree::new();
    let target_root = drive.dir("Photos").to_string_lossy().into_owned();
    let drive_letter = target_root.chars().next().unwrap().to_ascii_uppercase();
    let mut daemon = media_daemon(&[SECOND_DRIVE_ROOT, &target_root]);
    index_second_drive(&mut daemon, &source);
    let target_volume = add_volume(&daemon, "PHOTO-DRIVE", &format!("{drive_letter}:"), VolumeType::Ntfs);
    let mut expected = BTreeSet::new();
    for place in target.last.values() {
        let folder = drive.dir(&format!("Photos\\{}", place.parent_reference));
        cache(
            &mut daemon,
            drive_letter,
            place.parent_reference,
            &folder.to_string_lossy(),
        );
        if !place.deleted {
            drive.file(&format!("Photos\\{}\\{}", place.parent_reference, place.name));
            expected.insert(format!("{}\\{}", place.parent_reference, place.name));
        }
    }
    assert_eq!(
        expected.len(),
        35,
        "videos still on the target drive at the end of the capture"
    );

    let copy = DriveUsnBatch {
        drive_letter,
        changes: copied,
        next_usn: copy_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![copy], false),
        "copy replay requested a rescan"
    );
    let delete = DriveUsnBatch {
        drive_letter: 'S',
        changes: deleted,
        next_usn: delete_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![delete], false),
        "delete replay requested a rescan"
    );

    assert_eq!(indexed_files_below(&daemon, &target_root), expected);
    assert_moved_away(&daemon, &source);
    for entry in indexed(&daemon) {
        assert_eq!(entry.volume_id, target_volume, "{}", entry.full_path);
    }
}

#[test]
fn videos_moved_from_a_local_drive_to_a_samba_share_with_teracopy_are_indexed_on_the_share() {
    let (deleted, delete_usn) = fixture_changes(USN_VIDEOS_MOVED_TO_Z);
    let events = fixture_watcher_events(WATCH_VIDEOS_MOVED_FROM_S);
    let files = watched_files(&events);
    assert!(files.before.is_empty());
    assert_eq!(files.after.len(), 23);
    let share = TempTree::new();
    let share_root = share.path().to_string_lossy().into_owned();
    for path in &files.after {
        share.file(path);
    }
    let mut daemon = media_daemon(&[SECOND_DRIVE_ROOT, &share_root]);
    let source = journal_states(&deleted);
    index_second_drive(&mut daemon, &source);
    let share_volume = add_volume(&daemon, "NAS-SHARE", &share_root, VolumeType::Network);

    replay_watcher_events(&mut daemon, &events, &share_root);
    let delete = DriveUsnBatch {
        drive_letter: 'S',
        changes: deleted,
        next_usn: delete_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![delete], false),
        "delete replay requested a rescan"
    );

    assert_eq!(indexed_files_below(&daemon, &share_root), files.after);
    assert_moved_away(&daemon, &source);
    assert!(indexed(&daemon).iter().all(|entry| entry.volume_id == share_volume));
}

#[test]
fn videos_renamed_in_place_on_a_samba_share_end_at_their_final_names() {
    let events = fixture_watcher_events(WATCH_RENAMES);
    let files = watched_files(&events);
    assert_eq!(files.before.len(), 73, "existing videos the slice renames or removes");
    let share = TempTree::new();
    let share_root = share.path().to_string_lossy().into_owned();
    for path in &files.after {
        share.file(path);
    }
    let mut daemon = media_daemon(&[&share_root]);
    let share_volume = add_volume(&daemon, "NAS-SHARE", &share_root, VolumeType::Network);
    let seeded = files
        .folders_before
        .iter()
        .map(|path| (path, true))
        .chain(files.before.iter().map(|path| (path, false)));
    for (path, is_directory) in seeded {
        let full_path = format!("{share_root}\\{path}");
        let name = path.rsplit('\\').next().unwrap().to_string();
        daemon
            .database
            .as_ref()
            .unwrap()
            .insert_file(&FileEntry::new(share_volume, name, full_path, is_directory))
            .unwrap();
    }

    replay_watcher_events(&mut daemon, &events, &share_root);

    assert_eq!(indexed_files_below(&daemon, &share_root), files.after);
}

#[test]
fn videos_renamed_in_place_on_a_local_drive_end_at_their_final_names() {
    let (changes, next_usn) = fixture_changes(USN_VIDEO_RENAMES);
    let states = journal_states(&changes);
    assert_eq!(states.first.len(), 40);
    let mut daemon = media_daemon(&[SECOND_DRIVE_ROOT]);
    index_second_drive(&mut daemon, &states);

    let batch = DriveUsnBatch {
        drive_letter: 'S',
        changes,
        next_usn,
    };
    assert!(
        !daemon.apply_usn_batches(vec![batch], false),
        "rename replay requested a rescan"
    );

    let expected: BTreeSet<String> = states
        .last
        .values()
        .filter(|place| !place.deleted)
        .map(|place| format!("{}\\{}", place.parent_reference, place.name))
        .collect();
    assert_eq!(indexed_files_below(&daemon, SECOND_DRIVE_ROOT), expected);
    for (&reference, place) in &states.last {
        let entry = daemon
            .database
            .as_ref()
            .unwrap()
            .get_file_by_path(&second_drive_path(place))
            .unwrap();
        if !place.deleted {
            assert_eq!(entry.unwrap().mft_reference, Some(reference), "{}", place.name);
        }
    }
}

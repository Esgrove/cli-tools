//! Loader for the captured NTFS buffers in `tests/fixtures`.
//!
//! Each fixture file holds the output buffers of real `FSCTL_ENUM_USN_DATA` or `FSCTL_READ_USN_JOURNAL` calls,
//! every buffer stored as its little-endian `u32` byte length followed by the bytes `DeviceIoControl` returned.
//! See `tests/fixtures/README.md` for how the buffers were captured and sanitized.

use std::path::PathBuf;

/// Real `FSCTL_ENUM_USN_DATA` buffers from a Windows 11 system drive.
pub const MFT_ENUM_SYSTEM_DRIVE: &str = "mft_enum_c.bin";

/// Real `FSCTL_ENUM_USN_DATA` buffers from a data drive with an uppercase `$RECYCLE.BIN`.
pub const MFT_ENUM_DATA_DRIVE: &str = "mft_enum_d.bin";

/// Two consecutive `FSCTL_READ_USN_JOURNAL` buffers of `USN_RECORD_V2` records from a system drive.
pub const USN_JOURNAL_V2: &str = "usn_journal_c_v2.bin";

/// One `FSCTL_READ_USN_JOURNAL` buffer of `USN_RECORD_V3` records from a system drive.
pub const USN_JOURNAL_V3: &str = "usn_journal_c_v3.bin";

/// The last two journal reads of a data drive, ending with the header-only buffer at the end of the journal.
pub const USN_JOURNAL_TAIL: &str = "usn_journal_n_tail.bin";

/// One journal read where a directory is renamed in place, its files and then itself are deleted,
/// and its MFT reference is reused for a new file.
pub const USN_JOURNAL_NESTED_DELETE: &str = "usn_journal_c_nested.bin";

/// One journal read where a directory is deleted with POSIX semantics by renaming it into `$Extend\$Deleted`.
pub const USN_JOURNAL_POSIX_DELETE: &str = "usn_journal_c_posix_delete.bin";

/// The `USN_JOURNAL_DATA_V2` returned by `FSCTL_QUERY_USN_JOURNAL` for eight NTFS volumes.
pub const USN_JOURNAL_INFO: &str = "usn_journal_info.bin";

/// Real `FSCTL_ENUM_USN_DATA` records of a photo drive: two photo folders with nested subfolders,
/// their parent folders, and the recycle bin folder of the drive.
pub const MFT_ENUM_PHOTO_DRIVE: &str = "mft_enum_g_photos.bin";

/// Real `FSCTL_ENUM_USN_DATA` records of a video drive: a video folder and a video file with their parents.
pub const MFT_ENUM_VIDEO_DRIVE: &str = "mft_enum_m_videos.bin";

/// Journal records of the photo drive: two photo folders moved up out of a wrapper folder,
/// the wrapper sent to the recycle bin, and later deleted for good.
#[cfg(windows)]
pub const USN_PHOTO_FOLDER_MOVE: &str = "usn_g_photo_folder_move.bin";

/// Journal records of the video drive: a video folder moved between folders three times,
/// and a video file moved to another folder and then renamed twice.
#[cfg(windows)]
pub const USN_VIDEO_MOVES: &str = "usn_m_video_moves.bin";

/// Journal records of a nested photo folder copied in to a second drive while it is moved from the photo drive.
#[cfg(windows)]
pub const USN_PHOTO_FOLDER_COPY_IN: &str = "usn_s_photo_folder_copy_in.bin";

/// Journal records of the same nested photo folder deleted from the photo drive after the copy.
#[cfg(windows)]
pub const USN_PHOTO_FOLDER_DELETE_OUT: &str = "usn_g_photo_folder_delete_out.bin";

/// Journal records of videos `TeraCopy` moved from the second drive to the photo drive, deleted from the second drive.
#[cfg(windows)]
pub const USN_VIDEOS_MOVED_TO_G: &str = "usn_s_videos_moved_to_g.bin";

/// Journal records of the same videos `TeraCopy` copied in to the photo drive.
#[cfg(windows)]
pub const USN_VIDEOS_MOVED_FROM_S: &str = "usn_g_videos_moved_from_s.bin";

/// Journal records of videos `TeraCopy` moved from the second drive to a Samba share, deleted from the second drive.
#[cfg(windows)]
pub const USN_VIDEOS_MOVED_TO_Z: &str = "usn_s_videos_moved_to_z.bin";

/// Watcher events of the Samba share while `TeraCopy` copied the same videos in.
#[cfg(windows)]
pub const WATCH_VIDEOS_MOVED_FROM_S: &str = "watch_z_videos_moved_from_s.jsonl";

/// A slice of watcher events of the Samba share during a batch of in-place video renames.
#[cfg(windows)]
pub const WATCH_RENAMES: &str = "watch_z_renames.jsonl";

/// Journal records of videos renamed within their folders on the second drive, some of them three times.
#[cfg(windows)]
pub const USN_VIDEO_RENAMES: &str = "usn_s_video_renames.bin";

/// One watcher event of a fixture, at its time after the first event of the fixture.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub struct CapturedWatcherEvent {
    /// Milliseconds after the first event of the fixture.
    pub milliseconds: u64,
    /// Event kind label of the `watch_capture` example, such as "create" or "rename-from".
    pub kind: String,
    /// Paths the event names.
    pub paths: Vec<String>,
}

/// Return the path of the fixture file `name`.
pub fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Read the length-prefixed buffers stored in the fixture file `name`.
pub fn fixture_buffers(name: &str) -> Vec<Vec<u8>> {
    let path = fixture_path(name);
    let data = std::fs::read(&path).unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()));
    let mut buffers = Vec::new();
    let mut remaining = data.as_slice();
    while let Some((length_bytes, rest)) = remaining.split_first_chunk::<4>() {
        let length = u32::from_le_bytes(*length_bytes) as usize;
        let (buffer, rest) = rest.split_at(length);
        buffers.push(buffer.to_vec());
        remaining = rest;
    }
    assert!(remaining.is_empty(), "fixture {name} ends with a partial length prefix");
    buffers
}

/// Read the watcher events of a JSON lines fixture written by the `watch_capture` example.
#[cfg(windows)]
pub fn fixture_watcher_events(name: &str) -> Vec<CapturedWatcherEvent> {
    let path = fixture_path(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read fixture {}: {error}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("a fixture line is JSON");
            CapturedWatcherEvent {
                milliseconds: value["milliseconds"].as_u64().expect("event time"),
                kind: value["kind"].as_str().expect("event kind").to_string(),
                paths: value["paths"]
                    .as_array()
                    .expect("event paths")
                    .iter()
                    .map(|path| path.as_str().expect("event path").to_string())
                    .collect(),
            }
        })
        .collect()
}

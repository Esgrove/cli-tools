//! Fixtures of the Windows media move replays: journal records and watcher events of photo and video moves.
//!
//! Only the replay tests in `daemon/test_media_move_replay.rs` and `daemon/test_teracopy_replay.rs` use them,
//! and those run on Windows only, since they index drive letter paths.

use super::fixture_path;

/// Journal records of the photo drive: two photo folders moved up out of a wrapper folder,
/// the wrapper sent to the recycle bin, and later deleted for good.
pub const USN_PHOTO_FOLDER_MOVE: &str = "usn_g_photo_folder_move.bin";

/// Journal records of the video drive: a video folder moved between folders three times,
/// and a video file moved to another folder and then renamed twice.
pub const USN_VIDEO_MOVES: &str = "usn_m_video_moves.bin";

/// Journal records of a nested photo folder copied in to a second drive while it is moved from the photo drive.
pub const USN_PHOTO_FOLDER_COPY_IN: &str = "usn_s_photo_folder_copy_in.bin";

/// Journal records of the same nested photo folder deleted from the photo drive after the copy.
pub const USN_PHOTO_FOLDER_DELETE_OUT: &str = "usn_g_photo_folder_delete_out.bin";

/// Journal records of videos `TeraCopy` moved from the second drive to the photo drive, deleted from the second drive.
pub const USN_VIDEOS_MOVED_TO_G: &str = "usn_s_videos_moved_to_g.bin";

/// Journal records of the same videos `TeraCopy` copied in to the photo drive.
pub const USN_VIDEOS_MOVED_FROM_S: &str = "usn_g_videos_moved_from_s.bin";

/// Journal records of videos `TeraCopy` moved from the second drive to a Samba share, deleted from the second drive.
pub const USN_VIDEOS_MOVED_TO_Z: &str = "usn_s_videos_moved_to_z.bin";

/// Watcher events of the Samba share while `TeraCopy` copied the same videos in.
pub const WATCH_VIDEOS_MOVED_FROM_S: &str = "watch_z_videos_moved_from_s.jsonl";

/// A slice of watcher events of the Samba share during a batch of in-place video renames.
pub const WATCH_RENAMES: &str = "watch_z_renames.jsonl";

/// Journal records of videos renamed within their folders on the second drive, some of them three times.
pub const USN_VIDEO_RENAMES: &str = "usn_s_video_renames.bin";

/// One watcher event of a fixture, at its time after the first event of the fixture.
#[derive(Debug, Clone)]
pub struct CapturedWatcherEvent {
    /// Milliseconds after the first event of the fixture.
    pub milliseconds: u64,
    /// Event kind label of the `watch_capture` example, such as "create" or "rename-from".
    pub kind: String,
    /// Paths the event names.
    pub paths: Vec<String>,
}

/// Read the watcher events of a JSON lines fixture written by the `watch_capture` example.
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

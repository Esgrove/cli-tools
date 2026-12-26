//! Tag write round trips with large binary frames, and the recovery of frames from tags lofty rejects.
//!
//! Serato keeps its data in `GEOB` frames, and many files carry large `APIC` cover art.
//! Text frames written after these frames must survive the next read,
//! and a malformed frame must only remove itself, not the frames around it.

use std::borrow::Cow;
use std::path::Path;

use lofty::id3::v2::{BinaryFrame, Frame, FrameId, Id3v2Tag};
use lofty::prelude::Accessor;
use tempfile::TempPath;
use track_rename::file_format::FileFormat;
use track_rename::tags::{FileTags, write_tags};
use track_rename::track::Track;

/// MP3 with Serato `GEOB` frames and artist and album tags, but no title tag.
const MISSING_TITLE_MP3: &str = "tests/files/missing_title/Missing Title - Song - 16-44.mp3";

/// MP3 without any tags, whose audio the generated files reuse.
const NO_TAGS_MP3: &str = "tests/files/no_tags/No Tags - Song - 16-44.mp3";

/// `COMM` frame body with an unknown text encoding, which lofty rejects.
const BROKEN_COMMENT: &[u8] = b"\x07engbroken\0comment";

/// Copy a file to a unique temporary MP3 path.
fn temp_copy(source: &Path) -> TempPath {
    let path = tempfile::Builder::new()
        .prefix("track-rename-roundtrip-")
        .suffix(".mp3")
        .tempfile()
        .expect("Failed to create temp file")
        .into_temp_path();
    std::fs::copy(source, &path).expect("Failed to copy test file");
    path
}

/// Write the given tag bytes in front of the untagged test audio, as a new temporary MP3.
fn temp_mp3_with_tag(tag: &[u8]) -> TempPath {
    let path = temp_copy(Path::new(NO_TAGS_MP3));
    let mut bytes = tag.to_vec();
    bytes.extend(std::fs::read(NO_TAGS_MP3).expect("Failed to read untagged audio"));
    std::fs::write(&path, bytes).expect("Failed to write generated MP3");
    path
}

/// Read the tags of the file at the given path through track-rename.
fn read_tags(path: &Path) -> FileTags {
    let track = Track::try_from_path(path).expect("Failed to create Track");
    FileTags::read(&track, false).expect("Failed to read tags")
}

/// Return the `ID3v2` frames with the given id, in tag order.
fn frames_with_id(tags: &FileTags, id: &str) -> Vec<Frame<'static>> {
    tags.get_id3()
        .expect("Expected an ID3v2 tag")
        .into_iter()
        .filter(|frame| frame.id_str() == id)
        .cloned()
        .collect()
}

/// Return the bodies of the binary frames with the given id, in tag order.
///
/// Frame flags are left out, since the writer clears the ones whose contents lofty has already decoded.
fn binary_bodies(tags: &FileTags, id: &str) -> Vec<Vec<u8>> {
    frames_with_id(tags, id)
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Binary(binary) => Some(binary.data.into_owned()),
            _ => None,
        })
        .collect()
}

/// Return the body of the undecoded binary frame with the given id, if the tag has one.
fn undecoded_body(tags: &FileTags, id: &str) -> Option<Vec<u8>> {
    frames_with_id(tags, id).into_iter().find_map(|frame| match frame {
        Frame::Binary(binary) => Some(binary.data.into_owned()),
        _ => None,
    })
}

/// Return the recording date of the tag, if it has a valid one.
fn recording_date(tags: &FileTags) -> Option<String> {
    frames_with_id(tags, "TDRC").into_iter().find_map(|frame| match frame {
        Frame::Timestamp(timestamp) => Some(timestamp.timestamp.to_string()),
        _ => None,
    })
}

/// Write formatted artist and title tags to the file and return the track.
fn write_artist_and_title(path: &Path, artist: &str, title: &str) -> Track {
    let mut track = Track::try_from_path(path).expect("Failed to create Track");
    let mut tags = FileTags::read(&track, false).expect("Failed to read tags");
    track.tags.formatted_artist = artist.to_string();
    track.tags.formatted_title = title.to_string();
    track.tags.formatted_album = tags.album().map_or_default(Cow::into_owned);
    track.tags.formatted_genre = tags.genre().map_or_default(Cow::into_owned);
    write_tags(&track, &mut tags).expect("Failed to write tags");
    track
}

/// Encode a value as a four-byte syncsafe integer.
fn syncsafe(value: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| ((value >> shift) & 0x7f) as u8)
}

/// Encode one `ID3v2.3` frame with the given id and body.
fn id3v23_frame(id: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut frame = id.to_vec();
    frame.extend_from_slice(&u32::try_from(body.len()).expect("Frame fits in u32").to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(body);
    frame
}

/// Encode an `ID3v2.3` tag holding the given frames, followed by padding.
fn id3v23_tag(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut body: Vec<u8> = frames.concat();
    body.extend_from_slice(&[0; 64]);
    let mut tag = b"ID3\x03\x00\x00".to_vec();
    tag.extend_from_slice(&syncsafe(body.len()));
    tag.extend(body);
    tag
}

/// Encode an `ID3v2.3` Latin-1 text frame.
fn text_frame(id: [u8; 4], text: &str) -> Vec<u8> {
    let mut body = vec![0];
    body.extend_from_slice(text.as_bytes());
    id3v23_frame(id, &body)
}

#[test]
fn reads_fixture_without_title() {
    let path = temp_copy(Path::new(MISSING_TITLE_MP3));
    let tags = read_tags(&path);

    assert_eq!(tags.artist().as_deref(), Some("Missing Title"));
    assert_eq!(tags.title(), None);
    assert_eq!(tags.album().as_deref(), Some("Missing Title"));
}

#[test]
fn title_written_after_serato_frames_survives_and_keeps_them() {
    let path = temp_copy(Path::new(MISSING_TITLE_MP3));
    let original = read_tags(&path);
    let original_geob = binary_bodies(&original, "GEOB");
    assert!(!original_geob.is_empty(), "Fixture should have Serato GEOB frames");

    write_artist_and_title(&path, "Missing Title", "Song");

    let written = read_tags(&path);
    assert_eq!(written.artist().as_deref(), Some("Missing Title"));
    assert_eq!(written.title().as_deref(), Some("Song"));
    assert_eq!(written.album().as_deref(), Some("Missing Title"));
    assert_eq!(binary_bodies(&written, "GEOB"), original_geob);
    assert_eq!(written.version_label(), "ID3v2.4");
}

#[test]
fn text_frames_survive_large_binary_frames() {
    let path = temp_copy(Path::new(NO_TAGS_MP3));
    let mut tag = Id3v2Tag::new();
    let geob_data: Vec<u8> = (0..24 * 1024).map(|index| (index % 251) as u8).collect();
    let mut geob = b"\0application/octet-stream\0\0Serato Offsets_\0".to_vec();
    geob.extend(&geob_data);
    tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid(Cow::Borrowed("GEOB")),
        geob.clone(),
    )));
    let apic_data: Vec<u8> = (0..140 * 1024).map(|index| (index % 241) as u8).collect();
    tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid(Cow::Borrowed("PRIV")),
        [b"cover\0".as_slice(), &apic_data].concat(),
    )));
    FileTags::Id3(tag)
        .save_to_path(&path, FileFormat::Mp3)
        .expect("Failed to write large frames");

    write_artist_and_title(&path, "Large Frames", "Song");

    let written = read_tags(&path);
    assert_eq!(written.artist().as_deref(), Some("Large Frames"));
    assert_eq!(written.title().as_deref(), Some("Song"));
    assert_eq!(frames_with_id(&written, "GEOB").len(), 1);
    assert_eq!(frames_with_id(&written, "PRIV").len(), 1);
}

#[test]
fn writing_twice_keeps_the_same_frames() {
    let path = temp_copy(Path::new(MISSING_TITLE_MP3));
    write_artist_and_title(&path, "Missing Title", "Song");
    let first = std::fs::read(&path).expect("Failed to read written file");

    write_artist_and_title(&path, "Missing Title", "Song");

    assert_eq!(std::fs::read(&path).expect("Failed to read written file"), first);
}

#[test]
fn reads_frames_around_a_rejected_frame() {
    // A COMM frame with an unknown text encoding makes lofty reject the whole tag.
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TPE1", "Recovered Artist"),
        id3v23_frame(*b"COMM", BROKEN_COMMENT),
        text_frame(*b"TIT2", "Recovered Title"),
    ]));
    let track = Track::try_from_path(&path).expect("Failed to create Track");
    assert!(
        FileTags::read_quiet(&track).is_none(),
        "An unreadable frame should make the quiet read fall back to the reporting read"
    );

    let tags = FileTags::read(&track, false).expect("Frames should be recovered");

    assert_eq!(tags.artist().as_deref(), Some("Recovered Artist"));
    assert_eq!(tags.title().as_deref(), Some("Recovered Title"));
    assert_eq!(undecoded_body(&tags, "COMM"), Some(BROKEN_COMMENT.to_vec()));
}

#[test]
fn reads_frames_after_a_url_frame_that_starts_with_a_null() {
    // lofty stops reading the whole tag after a URL frame whose text ends before the frame does.
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        id3v23_frame(*b"WFED", b"\0www.example.com"),
        text_frame(*b"TPE1", "Artist After"),
        text_frame(*b"TIT2", "Title After"),
    ]));

    let tags = read_tags(&path);

    assert_eq!(tags.artist().as_deref(), Some("Artist After"));
    assert_eq!(tags.title().as_deref(), Some("Title After"));
}

#[test]
fn writing_keeps_unreadable_frames_unchanged() {
    // A popularimeter whose email is a control character, written by an unknown tagger.
    let popularimeter = b"\x01\0\x2b";
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TPE1", "artist"),
        id3v23_frame(*b"COMM", BROKEN_COMMENT),
        id3v23_frame(*b"POPM", popularimeter),
    ]));

    write_artist_and_title(&path, "Artist", "Title");

    let tags = FileTags::read(&Track::try_from_path(&path).expect("Failed to create Track"), false)
        .expect("The written tag should read");
    assert_eq!(tags.artist().as_deref(), Some("Artist"));
    assert_eq!(tags.title().as_deref(), Some("Title"));
    assert_eq!(undecoded_body(&tags, "COMM"), Some(BROKEN_COMMENT.to_vec()));
    assert_eq!(undecoded_body(&tags, "POPM"), Some(popularimeter.to_vec()));
}

#[test]
fn repairs_clearly_wrong_date_and_volume_frames() {
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TPE1", "Artist"),
        text_frame(*b"TDRL", "www.example.com"),
        text_frame(*b"TYER", "19.4.2016"),
        id3v23_frame(*b"RVA2", b"\0\x10\0\0\0\0\0\0\0\0"),
    ]));
    let track = Track::try_from_path(&path).expect("Failed to create Track");

    let read = FileTags::read_reporting(&track, false).expect("Tags should be read");

    assert_eq!(
        read.repairs(),
        [
            "TDRL removed \"www.example.com\", which is not a date",
            "TYER replaced \"19.4.2016\" with TDRC 2016-04-19",
            "RVA2 removed invalid relative volume adjustment",
        ]
    );
    assert_eq!(read.tags.artist().as_deref(), Some("Artist"));
    assert_eq!(frames_with_id(&read.tags, "TDRL"), [] as [Frame<'_>; 0]);
    assert_eq!(frames_with_id(&read.tags, "RVA2"), [] as [Frame<'_>; 0]);
    assert_eq!(recording_date(&read.tags), Some(String::from("2016-04-19")));
}

#[test]
fn writing_puts_repaired_frames_in_the_file() {
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TPE1", "Artist"),
        text_frame(*b"TDRL", "www.example.com"),
        text_frame(*b"TYER", "19.4.2016"),
    ]));

    let track = write_artist_and_title(&path, "Artist", "Title");

    let read = FileTags::read_reporting(&track, false).expect("The written tag should read");
    assert_eq!(read.unreadable, []);
    assert_eq!(frames_with_id(&read.tags, "TDRL"), [] as [Frame<'_>; 0]);
    assert_eq!(recording_date(&read.tags), Some(String::from("2016-04-19")));
}

#[test]
fn writing_keeps_a_value_that_an_empty_duplicate_follows() {
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TIT2", "Title"),
        text_frame(*b"TALB", "Album"),
        text_frame(*b"TALB", ""),
    ]));

    let track = write_artist_and_title(&path, "Artist", "Title");

    let tags = FileTags::read(&track, false).expect("The written tag should read");
    let id3 = tags.get_id3().expect("Expected an ID3v2 tag");
    assert_eq!(id3.album().as_deref(), Some("Album"));
}

#[test]
fn leaves_out_unreadable_compressed_frames() {
    // A compressed frame without its data length indicator cannot be decoded or kept as is.
    let mut compressed = id3v23_frame(*b"TIT1", b"\0group");
    if let Some(format_flags) = compressed.get_mut(9) {
        *format_flags = 0x80;
    }
    let path = temp_mp3_with_tag(&id3v23_tag(&[compressed, text_frame(*b"TPE1", "Artist")]));

    let tags = read_tags(&path);

    assert_eq!(tags.artist().as_deref(), Some("Artist"));
    assert_eq!(frames_with_id(&tags, "TIT1"), [] as [lofty::id3::v2::Frame<'_>; 0]);
}

#[test]
fn reads_ufid_and_priv_frames_without_owner_terminator() {
    let path = temp_mp3_with_tag(&id3v23_tag(&[
        id3v23_frame(*b"UFID", b"beatport-track-id"),
        id3v23_frame(*b"PRIV", b"private-data"),
        text_frame(*b"TALB", "Album After"),
        text_frame(*b"TPE1", "Artist"),
    ]));
    let track = Track::try_from_path(&path).expect("Failed to create Track");

    let tags = FileTags::read_quiet(&track).expect("Unterminated owners should not fail the tag");

    assert_eq!(tags.album().as_deref(), Some("Album After"));
    assert_eq!(tags.artist().as_deref(), Some("Artist"));
}

#[test]
fn reads_numeric_genre_and_id3v22_tags() {
    let genre_path = temp_mp3_with_tag(&id3v23_tag(&[
        text_frame(*b"TPE1", "Artist"),
        text_frame(*b"TCON", "(31)"),
    ]));
    assert_eq!(read_tags(&genre_path).genre().as_deref(), Some("Trance"));

    let mut frame = b"TP1".to_vec();
    frame.extend_from_slice(&[0, 0, 7, 0]);
    frame.extend_from_slice(b"Artist");
    let mut body = frame;
    body.extend_from_slice(&[0; 16]);
    let mut tag = b"ID3\x02\x00\x00".to_vec();
    tag.extend_from_slice(&syncsafe(body.len()));
    tag.extend(body);
    let v22_path = temp_mp3_with_tag(&tag);
    let tags = read_tags(&v22_path);
    assert_eq!(tags.artist().as_deref(), Some("Artist"));
    assert_eq!(tags.version_label(), "ID3v2.2");
}

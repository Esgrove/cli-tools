//! Reading the `ID3v2` tag of an MP3 or AIFF file one frame at a time.
//!
//! lofty fails the whole tag when the content of one frame it parses is malformed,
//! such as a `COMM` frame with an invalid text encoding or a compressed frame without its data length.
//! It also stops reading silently when a frame's content ends before its size,
//! for example a `WFED` URL frame whose text starts with a null byte,
//! because the rest of that frame is then read as the next frame header.
//! This module walks the raw tag frame by frame using only the frame sizes,
//! and decodes each frame in its own isolated tag, so a malformed frame affects only itself.
//! A frame lofty rejects is repaired or removed when its content is clearly wrong, as `id3_repair` describes.
//! Otherwise it is kept undecoded as a binary frame when its body is stored as is,
//! so writing the tag back leaves it unchanged.
//! An `ID3v2.4` tag whose frame sizes were written as plain big-endian integers
//! instead of syncsafe ones is walked again with plain sizes when the syncsafe walk fails or misaligns,
//! and its frames are decoded with their sizes rewritten as syncsafe.
//! Walking the raw tag also reads only the tag, where lofty's whole-file read scans the audio as well.
//! The approach follows the AudioBatch tag reader.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::Path;

use lofty::config::{ParseOptions, ParsingMode};
use lofty::error::FileParseError;
use lofty::file::AudioFile;
use lofty::id3::v2::util::synchsafe::UnsynchronizedStream;
use lofty::id3::v2::{BinaryFrame, Frame, FrameId, Id3v2Tag};
use lofty::iff::wav::WavFile;

use crate::id3_repair;

/// Length of an `ID3v2` tag header, and of the footer an `ID3v2.4` tag may have.
pub(super) const TAG_HEADER_BYTES: usize = 10;
/// Largest tag body read, 64 MiB.
const TAG_MAXIMUM_BYTES: usize = 64 * 1024 * 1024;
/// Offset of the major version byte in a tag header.
const VERSION_OFFSET: usize = 3;
/// Offset of the flags byte in a tag header.
const FLAGS_OFFSET: usize = 5;
/// Offset of the four syncsafe size bytes in a tag header.
const SIZE_OFFSET: usize = 6;
/// Tag header flag of tag-wide unsynchronisation.
const UNSYNCHRONISATION_FLAG: u8 = 0x80;
/// Tag header flag of an extended header.
const EXTENDED_HEADER_FLAG: u8 = 0x40;
/// Major version of `ID3v2.2`, whose frames have three-character ids and three-byte sizes.
const VERSION_2_2: u8 = 2;
/// Major version of `ID3v2.3`, whose frame sizes are plain big-endian integers.
const VERSION_2_3: u8 = 3;
/// Major version of `ID3v2.4`, whose frame sizes are syncsafe.
const VERSION_2_4: u8 = 4;
/// Length of an `ID3v2.2` frame id.
const FRAME_ID_BYTES_2_2: usize = 3;
/// Length of an `ID3v2.2` frame header.
const FRAME_HEADER_BYTES_2_2: usize = 6;
/// Length of an `ID3v2.3` or `ID3v2.4` frame id.
const FRAME_ID_BYTES: usize = 4;
/// Length of an `ID3v2.3` or `ID3v2.4` frame header.
const FRAME_HEADER_BYTES: usize = 10;
/// Length of a frame size field and of an extended header size field.
const SIZE_BYTES: usize = 4;
/// Bits of a syncsafe size byte that hold the value.
const SYNCSAFE_BITS: u32 = 7;
/// Mask of the value bits of a syncsafe size byte.
const SYNCSAFE_VALUE_MASK: u32 = 0x7f;
/// Length of the RIFF or FORM header: the container id, its size, and the form type.
pub(super) const CONTAINER_HEADER_BYTES: usize = 12;
/// Length of a chunk id, a container id, and a form type.
pub(super) const CHUNK_ID_BYTES: usize = 4;
/// Length of a chunk header: the chunk id and its size.
pub(super) const CHUNK_HEADER_BYTES: usize = 8;

/// A frame that lofty could not decode even on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableFrame {
    /// Frame id as written in the file.
    pub id: String,
    /// Why lofty rejected the frame.
    pub reason: String,
    /// What was done with the frame.
    pub outcome: FrameOutcome,
}

/// The frames of a tag, and the frames among them that lofty could not decode.
#[derive(Debug, Clone)]
pub struct FrameTag {
    /// Tag with every frame that lofty accepts on its own, and the unreadable frames that could be kept.
    pub tag: Id3v2Tag,
    /// Frames that lofty rejects even on their own.
    pub unreadable: Vec<UnreadableFrame>,
}

/// The frames of an `ID3v2` tag in file order, located without decoding their contents.
struct RawTag {
    /// Tag header, with the tag-wide unsynchronisation of versions before 2.4 already undone.
    header: [u8; TAG_HEADER_BYTES],
    /// Tag body after the header.
    body: Vec<u8>,
    /// Byte ranges of the complete frames in `body`, headers included.
    frames: Vec<Range<usize>>,
    /// Whether the `ID3v2.4` frame sizes are plain big-endian integers instead of syncsafe ones.
    plain_sizes: bool,
}

/// What was done with a frame that lofty could not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameOutcome {
    /// The frame's content was clearly wrong, so it was replaced with a valid frame or removed.
    /// The description says what was wrong and what the repair does.
    Repaired(String),
    /// The frame is kept in the tag undecoded, as a binary frame that a write keeps unchanged.
    KeptUndecoded,
    /// The frame is left out, since its body is compressed, encrypted, or otherwise transformed,
    /// or it is from an `ID3v2.2` tag, and it cannot be kept as is.
    LeftOut,
}

impl UnreadableFrame {
    /// Return what the repair of the frame did, or `None` when the frame was not repaired.
    #[must_use]
    pub fn repair(&self) -> Option<&str> {
        match &self.outcome {
            FrameOutcome::Repaired(description) => Some(description),
            FrameOutcome::KeptUndecoded | FrameOutcome::LeftOut => None,
        }
    }
}

impl RawTag {
    /// Return the complete frames, headers included, in file order.
    fn frames(&self) -> impl Iterator<Item = &[u8]> {
        self.frames.iter().filter_map(|range| self.body.get(range.clone()))
    }

    /// Return a frame as a binary frame holding its body undecoded,
    /// or `None` when the body is not stored as is or the frame is from an `ID3v2.2` tag.
    fn undecoded_frame(&self, frame: &[u8]) -> Option<Frame<'static>> {
        let (id, body) = self.plain_frame(frame)?;
        let id = FrameId::new(Cow::Owned(id.to_string())).ok()?;
        Some(Frame::Binary(BinaryFrame::new(id, body.to_vec())))
    }

    /// Return the id and body of a frame whose body is stored as is,
    /// or `None` when the body is transformed or the frame is from an `ID3v2.2` tag.
    fn plain_frame<'frame>(&self, frame: &'frame [u8]) -> Option<(&'frame str, &'frame [u8])> {
        if self.header.get(VERSION_OFFSET) == Some(&VERSION_2_2) {
            return None;
        }
        let (header, body) = frame.split_at_checked(FRAME_HEADER_BYTES)?;
        let (id, flags) = header.split_at_checked(FRAME_ID_BYTES)?;
        if flags.last() != Some(&0) {
            return None;
        }
        Some((std::str::from_utf8(id).ok()?, body))
    }

    /// Return a frame as lofty reads it, with a plain `ID3v2.4` frame size rewritten as syncsafe.
    fn isolated_frame<'frame>(&self, frame: &'frame [u8]) -> Cow<'frame, [u8]> {
        if !self.plain_sizes {
            return Cow::Borrowed(frame);
        }
        let mut copy = frame.to_vec();
        let body_length = frame.len().saturating_sub(FRAME_HEADER_BYTES);
        if let Some(size) = copy.get_mut(FRAME_ID_BYTES..FRAME_ID_BYTES + SIZE_BYTES) {
            size.copy_from_slice(&syncsafe_bytes(body_length));
        }
        Cow::Owned(copy)
    }

    /// Return the length of a frame id in this tag's version.
    fn frame_id_length(&self) -> usize {
        if self.header.get(VERSION_OFFSET) == Some(&VERSION_2_2) {
            FRAME_ID_BYTES_2_2
        } else {
            FRAME_ID_BYTES
        }
    }
}

/// Read the `ID3v2` tag of an MP3 or AIFF file one frame at a time, isolating the frames lofty rejects.
///
/// An MP3 tag must start the file, and an AIFF tag is read from its `ID3 ` chunk.
/// Returns `None` when the file has no `ID3v2` tag there.
///
/// # Errors
///
/// Returns an error when the file cannot be read, or when the tag header or frame sizes cannot be walked.
pub fn read_id3v2(path: &Path, mpeg: bool) -> io::Result<Option<FrameTag>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    read_id3v2_from(&mut file, length, mpeg)
}

/// Read the `ID3v2` tag of MP3 or AIFF file contents one frame at a time, as [`read_id3v2`] does.
///
/// # Errors
///
/// Returns an error when the tag header or frame sizes cannot be walked.
pub fn read_id3v2_from_bytes(bytes: &[u8], mpeg: bool) -> io::Result<Option<FrameTag>> {
    read_id3v2_from(&mut Cursor::new(bytes), bytes.len() as u64, mpeg)
}

/// Decode a four-byte syncsafe integer, rejecting bytes with their high bit set.
pub(super) fn syncsafe_size(bytes: [u8; SIZE_BYTES]) -> io::Result<usize> {
    if bytes.iter().any(|byte| u32::from(*byte) > SYNCSAFE_VALUE_MASK) {
        return Err(invalid_data("Invalid syncsafe size"));
    }
    Ok(bytes
        .iter()
        .fold(0, |size, byte| (size << SYNCSAFE_BITS) | usize::from(*byte)))
}

/// Create an invalid data error with the given message.
pub(super) fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Locate and decode the tag of a reader holding a whole MP3 or AIFF file of the given length.
fn read_id3v2_from(reader: &mut (impl Read + Seek), length: u64, mpeg: bool) -> io::Result<Option<FrameTag>> {
    let raw = if mpeg {
        walk_tag(reader, length)?
    } else {
        find_container_tag(reader, length)?
    };
    Ok(raw.map(|raw| decode_frames(&raw)))
}

/// Decode every frame of a located tag on its own, keeping the frames lofty rejects undecoded where possible.
fn decode_frames(raw: &RawTag) -> FrameTag {
    let options = ParseOptions::new().read_properties(false);
    let strict_options = ParseOptions::new()
        .read_properties(false)
        .parsing_mode(ParsingMode::Strict);
    // An empty tag decoded from the file's header keeps its original version and flags.
    let mut tag = decode_isolated_frame(raw.header, &[], options)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut unreadable = Vec::new();
    for frame in raw.frames() {
        let decoded =
            decode_isolated_frame(raw.header, &raw.isolated_frame(frame), options).and_then(|decoded| match decoded {
                // lofty skips a frame it cannot parse and reads the rest of the tag, and keeps a wrong date as text,
                // so a strict read of the frame tells whether it was rejected and why.
                Some(tag) if tag.is_empty() || holds_date_as_text(&tag) => {
                    decode_isolated_frame(raw.header, &raw.isolated_frame(frame), strict_options).map(|_| Some(tag))
                }
                other => Ok(other),
            });
        match decoded {
            Ok(Some(decoded)) => {
                for decoded_frame in decoded {
                    match raw.undecoded_frame(frame) {
                        // A URL frame whose text starts with a null decodes as empty,
                        // and an empty frame is not written.
                        Some(binary) if matches!(&decoded_frame, Frame::Url(url) if url.url().is_empty()) => {
                            tag.insert(binary);
                        }
                        _ if is_empty_duplicate(&decoded_frame, &tag) => {}
                        _ => {
                            tag.insert(decoded_frame);
                        }
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                let repair = raw
                    .plain_frame(frame)
                    .and_then(|(id, body)| id3_repair::repair_frame(id, body, &tag));
                let outcome = if let Some(repair) = repair {
                    if let Some(repaired) = repair.frame {
                        tag.insert(repaired);
                    }
                    FrameOutcome::Repaired(repair.description)
                } else if let Some(binary) = raw.undecoded_frame(frame) {
                    tag.insert(binary);
                    FrameOutcome::KeptUndecoded
                } else {
                    FrameOutcome::LeftOut
                };
                unreadable.push(UnreadableFrame {
                    id: String::from_utf8_lossy(frame.get(..raw.frame_id_length()).unwrap_or_default()).into_owned(),
                    reason: error_chain(&error),
                    outcome,
                });
            }
        }
    }
    FrameTag { tag, unreadable }
}

/// Whether a text frame is empty while the tag already has a frame with its id.
///
/// Inserting it would replace the value of the earlier frame.
fn is_empty_duplicate(frame: &Frame<'_>, tag: &Id3v2Tag) -> bool {
    matches!(frame, Frame::Text(text) if text.value.is_empty()) && tag.get(frame.id()).is_some()
}

/// Whether a date frame was read as plain text, since its content is not a date.
fn holds_date_as_text(tag: &Id3v2Tag) -> bool {
    tag.into_iter()
        .any(|frame| matches!(frame, Frame::Text(_)) && id3_repair::is_date_frame(frame.id_str()))
}

/// Find the `ID3 ` chunk of an AIFF or WAV file and locate the frames of the tag in it.
fn find_container_tag(file: &mut (impl Read + Seek), length: u64) -> io::Result<Option<RawTag>> {
    let mut header = [0; CONTAINER_HEADER_BYTES];
    file.read_exact(&mut header)?;
    let (container_id, form_type) = header.split_at(CHUNK_ID_BYTES);
    let form_type = form_type.get(CHUNK_ID_BYTES..).unwrap_or_default();
    let little_endian = container_id == b"RIFF";
    if !(little_endian && form_type == b"WAVE" || container_id == b"FORM" && matches!(form_type, b"AIFF" | b"AIFC")) {
        return Err(invalid_data("Not an AIFF or WAV file"));
    }
    while file
        .stream_position()?
        .checked_add(CHUNK_HEADER_BYTES as u64)
        .is_some_and(|end| end <= length)
    {
        let mut chunk = [0; CHUNK_HEADER_BYTES];
        file.read_exact(&mut chunk)?;
        let [id_0, id_1, id_2, id_3, size_0, size_1, size_2, size_3] = chunk;
        let size_bytes = [size_0, size_1, size_2, size_3];
        let size = u64::from(if little_endian {
            u32::from_le_bytes(size_bytes)
        } else {
            u32::from_be_bytes(size_bytes)
        });
        let start = file.stream_position()?;
        if [id_0, id_1, id_2, id_3].eq_ignore_ascii_case(b"ID3 ") {
            return walk_tag(file, size.min(length.saturating_sub(start)));
        }
        // A truncated chunk ends the file, so no tag can follow it.
        let Some(end) = start.checked_add(size).filter(|end| *end <= length) else {
            break;
        };
        file.seek(SeekFrom::Start(end + size % 2))?;
    }
    Ok(None)
}

/// Locate the frames of the tag at the current position without decoding them.
///
/// Returns `None` when the bytes at the current position are not an `ID3v2` tag.
fn walk_tag(file: &mut impl Read, available: u64) -> io::Result<Option<RawTag>> {
    if available < TAG_HEADER_BYTES as u64 {
        return Ok(None);
    }
    let mut header = [0; TAG_HEADER_BYTES];
    file.read_exact(&mut header)?;
    let [i, d, three, version, _revision, flags, size_0, size_1, size_2, size_3] = header;
    if [i, d, three] != *b"ID3" {
        return Ok(None);
    }
    if !matches!(version, VERSION_2_2..=VERSION_2_4) {
        return Err(invalid_data("Unsupported ID3 version"));
    }
    let length = syncsafe_size([size_0, size_1, size_2, size_3])?;
    if length > TAG_MAXIMUM_BYTES || length as u64 > available - TAG_HEADER_BYTES as u64 {
        return Err(invalid_data("Oversized or truncated ID3 tag"));
    }
    let mut body = vec![0; length];
    file.read_exact(&mut body)?;
    if version < VERSION_2_4 && flags & UNSYNCHRONISATION_FLAG != 0 {
        let mut decoded = Vec::with_capacity(body.len());
        UnsynchronizedStream::new(body.as_slice()).read_to_end(&mut decoded)?;
        body = decoded;
        if let Some(header_flags) = header.get_mut(FLAGS_OFFSET) {
            *header_flags &= !UNSYNCHRONISATION_FLAG;
        }
    }
    let mut position = 0;
    if version >= VERSION_2_3 && flags & EXTENDED_HEADER_FLAG != 0 {
        let size = first_four(&body).ok_or_else(|| invalid_data("Truncated extended ID3 header"))?;
        position = if version == VERSION_2_4 {
            syncsafe_size(size)?
        } else {
            u32::from_be_bytes(size) as usize + SIZE_BYTES
        };
        if position > body.len() {
            return Err(invalid_data("Truncated extended ID3 header"));
        }
    }
    let syncsafe_walk = walk_frames(&body, position, version, false);
    let (frames, plain_sizes) = if version == VERSION_2_4
        && !syncsafe_walk
            .as_ref()
            .is_ok_and(|frames| frames_are_valid(&body, frames))
    {
        // Some taggers write ID3v2.4 frame sizes as plain big-endian integers like ID3v2.3.
        // Such a size is either rejected as syncsafe or misaligns the walk,
        // so the plain reading replaces the syncsafe one only when it walks the whole tag cleanly.
        match walk_frames(&body, position, version, true) {
            Ok(frames) if frames_are_valid(&body, &frames) => (frames, true),
            _ => (syncsafe_walk?, false),
        }
    } else {
        (syncsafe_walk?, false)
    };
    Ok(Some(RawTag {
        header,
        body,
        frames,
        plain_sizes,
    }))
}

/// Locate the frames of a tag body from the given position until the padding or the end of the body.
///
/// `plain_sizes` reads `ID3v2.4` frame sizes as plain big-endian integers instead of syncsafe ones.
fn walk_frames(body: &[u8], mut position: usize, version: u8, plain_sizes: bool) -> io::Result<Vec<Range<usize>>> {
    let frame_header_length = if version == VERSION_2_2 {
        FRAME_HEADER_BYTES_2_2
    } else {
        FRAME_HEADER_BYTES
    };
    let mut frames = Vec::new();
    while body.get(position).is_some_and(|byte| *byte != 0) {
        let frame_header = body
            .get(position..position + frame_header_length)
            .ok_or_else(|| invalid_data("Truncated ID3 frame header"))?;
        let end = position + frame_header_length + frame_size(version, frame_header, plain_sizes)?;
        if end > body.len() {
            return Err(invalid_data("Truncated ID3 frame"));
        }
        frames.push(position..end);
        position = end;
    }
    Ok(frames)
}

/// Return true when every frame id of a walk is four characters of "A" to "Z" and "0" to "9",
/// and only zero padding follows the last frame.
fn frames_are_valid(body: &[u8], frames: &[Range<usize>]) -> bool {
    let ids_valid = frames.iter().all(|frame| {
        body.get(frame.start..frame.start + FRAME_ID_BYTES)
            .is_some_and(|id| id.iter().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()))
    });
    let padding_start = frames.last().map_or(0, |frame| frame.end);
    ids_valid
        && body
            .get(padding_start..)
            .is_some_and(|padding| padding.iter().all(|byte| *byte == 0))
}

/// Return the body size of a frame from its header, whose layout the tag version sets.
///
/// `plain_sizes` reads an `ID3v2.4` size as a plain big-endian integer.
fn frame_size(version: u8, frame_header: &[u8], plain_sizes: bool) -> io::Result<usize> {
    if version == VERSION_2_2 {
        let size = frame_header
            .get(FRAME_ID_BYTES_2_2..FRAME_HEADER_BYTES_2_2)
            .ok_or_else(|| invalid_data("Truncated ID3 frame header"))?;
        return Ok(size.iter().fold(0, |size, byte| (size << 8) | usize::from(*byte)));
    }
    let size = frame_header
        .get(FRAME_ID_BYTES..)
        .and_then(first_four)
        .ok_or_else(|| invalid_data("Truncated ID3 frame header"))?;
    if version == VERSION_2_3 || plain_sizes {
        Ok(u32::from_be_bytes(size) as usize)
    } else {
        syncsafe_size(size)
    }
}

/// Decode one frame on its own, wrapped in the `ID3 ` chunk of a minimal WAV file,
/// so lofty's verdict on it does not depend on any other frame.
fn decode_isolated_frame(
    mut header: [u8; TAG_HEADER_BYTES],
    frame: &[u8],
    options: ParseOptions,
) -> Result<Option<Id3v2Tag>, FileParseError> {
    if let Some(flags) = header.get_mut(FLAGS_OFFSET) {
        *flags &= UNSYNCHRONISATION_FLAG;
    }
    let length = u32::try_from(frame.len()).map_err(|_| invalid_data("Oversized ID3 frame"))?;
    if let Some(size) = header.get_mut(SIZE_OFFSET..) {
        size.copy_from_slice(&syncsafe_bytes(frame.len()));
    }
    let chunk_length = TAG_HEADER_BYTES as u32 + length;
    // The RIFF size covers the form type, the chunk header, and the chunk with its pad byte.
    let form_length = (CHUNK_ID_BYTES + CHUNK_HEADER_BYTES) as u32 + chunk_length + chunk_length % 2;
    let mut bytes = Vec::with_capacity(CONTAINER_HEADER_BYTES + CHUNK_HEADER_BYTES + chunk_length as usize + 1);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&form_length.to_le_bytes());
    bytes.extend_from_slice(b"WAVEID3 ");
    bytes.extend_from_slice(&chunk_length.to_le_bytes());
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(frame);
    if !chunk_length.is_multiple_of(2) {
        bytes.push(0);
    }
    let mut wav = WavFile::read_from(&mut Cursor::new(bytes), options)?;
    Ok(wav.remove_id3v2())
}

/// Join an error with its sources, since lofty's own message only names the container that failed.
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(error), |error| error.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Encode a size as four syncsafe bytes, keeping its low 28 bits.
fn syncsafe_bytes(size: usize) -> [u8; SIZE_BYTES] {
    [3, 2, 1, 0].map(|group| ((size >> (group * SYNCSAFE_BITS)) & SYNCSAFE_VALUE_MASK as usize) as u8)
}

/// Return the first four bytes of a slice as an array.
fn first_four(bytes: &[u8]) -> Option<[u8; SIZE_BYTES]> {
    bytes.get(..SIZE_BYTES).and_then(|four| four.try_into().ok())
}

#[cfg(test)]
mod test_walk_tag {
    use super::*;

    use lofty::prelude::Accessor;

    /// Encode a tag size as four syncsafe bytes.
    fn syncsafe(size: usize) -> [u8; 4] {
        let size = u32::try_from(size).unwrap();
        [3, 2, 1, 0].map(|group| ((size >> (group * 7)) & 0x7f) as u8)
    }

    /// Build a tag of the given version and header flags around the body.
    fn tag(version: u8, flags: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![b'I', b'D', b'3', version, 0, flags];
        bytes.extend(syncsafe(body.len()));
        bytes.extend_from_slice(body);
        bytes
    }

    /// Build an `ID3v2.3` frame with a big-endian size and the given flag bytes.
    fn frame_v3(id: [u8; 4], flags: [u8; 2], body: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
        bytes.extend(flags);
        bytes.extend_from_slice(body);
        bytes
    }

    /// Build an `ID3v2.4` frame with a syncsafe size and no flags.
    fn frame_v4(id: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend(syncsafe(body.len()));
        bytes.extend([0, 0]);
        bytes.extend_from_slice(body);
        bytes
    }

    /// Build an `ID3v2.4` frame with a plain big-endian size, as some taggers write it, and no flags.
    fn frame_v4_plain(id: [u8; 4], body: &[u8]) -> Vec<u8> {
        frame_v3(id, [0, 0], body)
    }

    /// Build an `ID3v2.4` tag of frames with plain sizes, whose first frame has a text body of the given length.
    ///
    /// The four frames after it hold the album, the genre, the key, and the BPM.
    fn plain_size_tag(first_frame_length: usize) -> Vec<u8> {
        let mut first = vec![0];
        first.extend(std::iter::repeat_n(b'c', first_frame_length - 1));
        let mut body = frame_v4_plain(*b"COMM", &[&[0][..], b"eng", &first].concat());
        for (id, value) in [
            (*b"TALB", "Album"),
            (*b"TCON", "House"),
            (*b"TKEY", "8A"),
            (*b"TBPM", "124"),
        ] {
            body.extend(frame_v4_plain(id, &text(value)));
        }
        body.extend([0; 16]);
        tag(4, 0, &body)
    }

    /// Build an `ID3v2.2` frame with a three-character id and a three-byte size.
    fn frame_v2(id: [u8; 3], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len()).unwrap().to_be_bytes();
        let mut bytes = id.to_vec();
        bytes.extend(size.get(1..).unwrap());
        bytes.extend_from_slice(body);
        bytes
    }

    /// Body of a Latin-1 text frame.
    fn text(value: &str) -> Vec<u8> {
        let mut body = vec![0];
        body.extend_from_slice(value.as_bytes());
        body
    }

    /// Read a tag from MP3 bytes, expecting the walk to succeed and find a tag.
    fn read(bytes: &[u8]) -> FrameTag {
        read_id3v2_from_bytes(bytes, true).unwrap().unwrap()
    }

    /// Return the message of the walk error for MP3 bytes.
    fn error(bytes: &[u8]) -> String {
        read_id3v2_from_bytes(bytes, true).err().unwrap().to_string()
    }

    /// Wrap a tag in an AIFF file with a leading common chunk of the given length.
    fn aiff(tag_bytes: &[u8], leading_chunk_length: usize) -> Vec<u8> {
        let mut chunks = b"COMM".to_vec();
        chunks.extend(u32::try_from(leading_chunk_length).unwrap().to_be_bytes());
        chunks.extend(vec![0; leading_chunk_length + leading_chunk_length % 2]);
        chunks.extend(b"ID3 ");
        chunks.extend(u32::try_from(tag_bytes.len()).unwrap().to_be_bytes());
        chunks.extend_from_slice(tag_bytes);
        let mut bytes = b"FORM".to_vec();
        bytes.extend(u32::try_from(chunks.len() + 4).unwrap().to_be_bytes());
        bytes.extend(b"AIFF");
        bytes.extend(chunks);
        bytes
    }

    #[test]
    fn reads_text_frames_of_every_version() {
        let version_3 = tag(3, 0, &frame_v3(*b"TIT2", [0, 0], &text("Three")));
        let version_4 = tag(4, 0, &frame_v4(*b"TIT2", &text("Four")));
        let version_2 = tag(2, 0, &frame_v2(*b"TT2", &text("Two")));

        assert_eq!(read(&version_3).tag.title().as_deref(), Some("Three"));
        assert_eq!(read(&version_4).tag.title().as_deref(), Some("Four"));
        assert_eq!(read(&version_2).tag.title().as_deref(), Some("Two"));
    }

    #[test]
    fn an_empty_text_frame_does_not_replace_an_earlier_value() {
        let frames = [
            (*b"TPE1", "Artist"),
            (*b"TPE1", ""),
            (*b"TALB", ""),
            (*b"TALB", "Album"),
            (*b"TIT2", "First"),
            (*b"TIT2", "Second"),
        ];
        let body: Vec<u8> = frames
            .iter()
            .flat_map(|(id, value)| frame_v3(*id, [0, 0], &text(value)))
            .collect();
        let tag = read(&tag(3, 0, &body)).tag;
        assert_eq!(tag.artist().as_deref(), Some("Artist"));
        assert_eq!(tag.album().as_deref(), Some("Album"));
        assert_eq!(tag.title().as_deref(), Some("Second"));
    }

    #[test]
    fn stops_at_padding_after_the_frames() {
        let mut body = frame_v3(*b"TPE1", [0, 0], &text("Artist"));
        body.extend([0; 32]);

        let read = read(&tag(3, 0, &body));

        assert_eq!(read.tag.artist().as_deref(), Some("Artist"));
        assert_eq!(read.unreadable, Vec::new());
    }

    #[test]
    fn bytes_without_a_tag_header_have_no_tag() {
        assert!(
            read_id3v2_from_bytes(b"\xff\xfb\x90\x00 audio frames", true)
                .unwrap()
                .is_none()
        );
        assert!(read_id3v2_from_bytes(b"ID3", true).unwrap().is_none());
    }

    #[test]
    fn rejects_unsupported_versions_and_invalid_sizes() {
        assert_eq!(error(&tag(5, 0, &[])), "Unsupported ID3 version");
        assert_eq!(error(b"ID3\x03\x00\x00\x00\x00\x00\x80"), "Invalid syncsafe size");
        assert_eq!(
            error(b"ID3\x03\x00\x00\x00\x00\x01\x00rest"),
            "Oversized or truncated ID3 tag"
        );
    }

    #[test]
    fn rejects_truncated_frames_and_frame_headers() {
        let mut too_long = frame_v3(*b"TIT2", [0, 0], &text("Song"));
        too_long.truncate(too_long.len() - 2);
        let short_header = b"TIT2\x00\x00".to_vec();
        let invalid_v4_size = b"TIT2\x00\x00\x00\x80\x00\x00".to_vec();
        let short_v2_header = b"TT2\x00".to_vec();

        assert_eq!(error(&tag(3, 0, &too_long)), "Truncated ID3 frame");
        assert_eq!(error(&tag(3, 0, &short_header)), "Truncated ID3 frame header");
        assert_eq!(error(&tag(4, 0, &invalid_v4_size)), "Invalid syncsafe size");
        assert_eq!(error(&tag(2, 0, &short_v2_header)), "Truncated ID3 frame header");
    }

    #[test]
    fn skips_the_extended_header_of_versions_3_and_4() {
        let mut version_3 = vec![0, 0, 0, 6, 0, 0, 0, 0, 0, 0];
        version_3.extend(frame_v3(*b"TIT2", [0, 0], &text("Three")));
        let mut version_4 = vec![0, 0, 0, 6, 1, 0];
        version_4.extend(frame_v4(*b"TIT2", &text("Four")));

        assert_eq!(
            read(&tag(3, EXTENDED_HEADER_FLAG, &version_3)).tag.title().as_deref(),
            Some("Three")
        );
        assert_eq!(
            read(&tag(4, EXTENDED_HEADER_FLAG, &version_4)).tag.title().as_deref(),
            Some("Four")
        );
    }

    #[test]
    fn rejects_a_truncated_extended_header() {
        assert_eq!(
            error(&tag(3, EXTENDED_HEADER_FLAG, &[0, 0])),
            "Truncated extended ID3 header"
        );
        assert_eq!(
            error(&tag(3, EXTENDED_HEADER_FLAG, &[0, 0, 0, 40, 1])),
            "Truncated extended ID3 header"
        );
    }

    #[test]
    fn undoes_tag_wide_unsynchronisation_before_version_4() {
        let frame = frame_v3(*b"TIT2", [0, 0], &[0, b'A', 0xff, b'B']);
        let mut unsynchronised = Vec::new();
        for byte in frame {
            unsynchronised.push(byte);
            if byte == 0xff {
                unsynchronised.push(0);
            }
        }

        let read = read(&tag(3, UNSYNCHRONISATION_FLAG, &unsynchronised));

        assert_eq!(read.tag.title().as_deref(), Some("A\u{ff}B"));
    }

    #[test]
    fn keeps_a_frame_with_an_invalid_encoding_undecoded() {
        let mut body = frame_v3(*b"COMM", [0, 0], b"\x09eng\x00bad");
        body.extend(frame_v3(*b"TIT2", [0, 0], &text("Song")));

        let read = read(&tag(3, 0, &body));

        assert_eq!(read.tag.title().as_deref(), Some("Song"));
        let unreadable = read.unreadable.first().unwrap();
        assert_eq!(unreadable.id, "COMM");
        assert_eq!(unreadable.outcome, FrameOutcome::KeptUndecoded);
        assert_eq!(unreadable.repair(), None);
        assert!(
            read.tag
                .into_iter()
                .any(|frame| frame.id_str() == "COMM" && matches!(frame, Frame::Binary(_)))
        );
    }

    #[test]
    fn leaves_out_a_rejected_frame_with_a_transformed_body() {
        let body = frame_v3(*b"COMM", [0, 0x80], b"\x09eng\x00bad");

        let read = read(&tag(3, 0, &body));

        let unreadable = read.unreadable.first().unwrap();
        assert_eq!(unreadable.outcome, FrameOutcome::LeftOut);
        assert!(read.tag.is_empty());
    }

    #[test]
    fn leaves_out_a_rejected_version_2_frame() {
        let body = frame_v2(*b"COM", b"\x09eng\x00bad");

        let read = read(&tag(2, 0, &body));

        let unreadable = read.unreadable.first().unwrap();
        assert_eq!(unreadable.id, "COM");
        assert_eq!(unreadable.outcome, FrameOutcome::LeftOut);
    }

    #[test]
    fn finds_the_tag_chunk_of_an_aiff_file_after_an_odd_sized_chunk() {
        let tag_bytes = tag(3, 0, &frame_v3(*b"TIT2", [0, 0], &text("Aiff")));

        let read = read_id3v2_from_bytes(&aiff(&tag_bytes, 17), false).unwrap().unwrap();

        assert_eq!(read.tag.title().as_deref(), Some("Aiff"));
    }

    #[test]
    fn aiff_file_without_a_tag_chunk_has_no_tag() {
        let mut bytes = b"FORM\x00\x00\x00\x10AIFFCOMM\x00\x00\x00\x02\x00\x00".to_vec();
        assert!(read_id3v2_from_bytes(&bytes, false).unwrap().is_none());

        bytes.extend(b"SSND\x00\x00\x10\x00truncated");
        assert!(read_id3v2_from_bytes(&bytes, false).unwrap().is_none());
    }

    #[test]
    fn rejects_files_that_are_not_aiff_or_wav() {
        let error = read_id3v2_from_bytes(b"RIFF\x00\x00\x00\x00AVI LIST", false)
            .err()
            .unwrap();

        assert_eq!(error.to_string(), "Not an AIFF or WAV file");
    }

    #[test]
    fn reads_a_tag_from_a_file_on_disk() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let path = tree.file_with("tagged.mp3", tag(3, 0, &frame_v3(*b"TIT2", [0, 0], &text("Disk"))));

        let read = read_id3v2(&path, true).unwrap().unwrap();

        assert_eq!(read.tag.title().as_deref(), Some("Disk"));
        assert!(read_id3v2(&tree.join("missing.mp3"), true).is_err());
    }

    #[test]
    fn reads_version_4_frames_whose_plain_size_is_not_syncsafe() {
        let read = read(&plain_size_tag(200 - 4));

        assert_eq!(read.unreadable, Vec::new());
        assert_eq!(read.tag.album().as_deref(), Some("Album"));
        assert_eq!(read.tag.genre().as_deref(), Some("House"));
        assert_eq!(read.tag.get_text(&FrameId::Valid(Cow::Borrowed("TKEY"))), Some("8A"));
        assert_eq!(read.tag.get_text(&FrameId::Valid(Cow::Borrowed("TBPM"))), Some("124"));
        let comment = read.tag.comment().unwrap();
        assert_eq!(comment.len(), 199 - 4);
    }

    #[test]
    fn reads_version_4_frames_whose_plain_size_misaligns_the_syncsafe_walk() {
        let read = read(&plain_size_tag(256 - 4));

        assert_eq!(read.unreadable, Vec::new());
        assert_eq!(read.tag.album().as_deref(), Some("Album"));
        assert_eq!(read.tag.get_text(&FrameId::Valid(Cow::Borrowed("TBPM"))), Some("124"));
        assert_eq!(read.tag.comment().unwrap().len(), 255 - 4);
    }

    #[test]
    fn version_4_frames_with_syncsafe_sizes_keep_the_syncsafe_reading() {
        let mut body = frame_v4(*b"TIT2", &text("Song"));
        body.extend(frame_v4(*b"TALB", &text("Album")));

        let read = read(&tag(4, 0, &body));

        assert_eq!(read.tag.title().as_deref(), Some("Song"));
        assert_eq!(read.tag.album().as_deref(), Some("Album"));
    }

    #[test]
    fn version_4_frame_that_no_reading_can_walk_is_an_error() {
        let mut body = frame_v4_plain(*b"TIT2", &text("Song"));
        body.extend(b"TALB\x00\x00\x10\x00\x00\x00\x00Album");

        assert_eq!(error(&tag(4, 0, &body)), "Truncated ID3 frame");
    }

    #[test]
    fn version_4_plain_walk_with_an_invalid_frame_id_is_not_used() {
        // The size byte 200 is not syncsafe, so only the plain reading walks the tag,
        // but the second frame it finds has a lower case id, so that walk is rejected too.
        let mut body = frame_v4_plain(*b"TIT2", &[b'a'; 200]);
        body.extend(frame_v4_plain(*b"tit2", b"data"));

        assert!(read_id3v2_from_bytes(&tag(4, 0, &body), true).is_err());
    }

    #[test]
    fn version_4_walk_that_stops_early_on_a_zero_byte_uses_the_plain_sizes() {
        // The syncsafe reading of the 256 byte size is 128, which lands on the zeros inside the comment text,
        // so the syncsafe walk stops there as if the padding started, with frames still following.
        let mut comment = vec![0, b'e', b'n', b'g', 0];
        comment.extend([b'c'; 123]);
        comment.extend([0; 128]);
        let mut body = frame_v4_plain(*b"COMM", &comment);
        body.extend(frame_v4_plain(*b"TALB", &text("Album")));

        let read = read(&tag(4, 0, &body));

        assert_eq!(read.tag.album().as_deref(), Some("Album"));
    }

    #[test]
    fn plain_frame_size_is_rewritten_as_syncsafe_for_lofty() {
        assert_eq!(syncsafe_bytes(200), [0, 0, 1, 0x48]);
        assert_eq!(syncsafe_bytes(0x0fff_ffff), [0x7f; 4]);
        let raw = RawTag {
            header: [0; TAG_HEADER_BYTES],
            body: Vec::new(),
            frames: Vec::new(),
            plain_sizes: true,
        };
        let frame = frame_v4_plain(*b"TIT2", &[b'a'; 200]);

        let isolated = raw.isolated_frame(&frame);

        assert_eq!(isolated.get(4..8).unwrap(), [0, 0, 1, 0x48]);
        assert_eq!(isolated.get(8..).unwrap(), frame.get(8..).unwrap());
    }
}

//! Writing an `ID3v2` tag into an MP3 or AIFF file.
//!
//! lofty encodes the tag, and this module puts the encoded bytes in place itself,
//! because lofty's own file writers fail on files that other tools read and write without trouble.
//! It cannot identify an MP3 whose tag is followed by zeros before the first audio frame,
//! and when an AIFF has a stray byte after its last chunk,
//! it writes the new `ID3 ` chunk after that byte, out of alignment, so the tag cannot be found again.
//! An MP3 tag replaces the tag at the start of the file,
//! and an AIFF tag replaces the first `ID3 ` chunk, or is appended as a new chunk.
//! Every other byte of the file is kept as it is.
//!
//! The frames are written
//! without the grouping, compression, unsynchronisation, and data length flags they were read with,
//! since lofty has already decoded their contents.
//! Encrypted frames are left out, because nothing can decode them,
//! and lofty writes them with a frame size that leaves out their data length bytes, which corrupts the frames after them.

use std::io;
use std::ops::Range;
use std::path::Path;

use lofty::config::WriteOptions;
use lofty::id3::v2::{FrameFlags, Id3v2Tag, Id3v2TagFlags};
use lofty::prelude::TagExt;

/// Length of an `ID3v2` tag header, and of the footer an `ID3v2.4` tag may have.
const TAG_HEADER_BYTES: usize = 10;
/// Tag header flag of an `ID3v2.4` footer.
const FOOTER_FLAG: u8 = 0x10;
/// Bits of a syncsafe size byte that hold the value.
const SYNCSAFE_BITS: u32 = 7;
/// Length of the FORM header: the container id, its size, and the form type.
const FORM_HEADER_BYTES: usize = 12;
/// Length of a chunk id and of a form type.
const CHUNK_ID_BYTES: usize = 4;
/// Length of a chunk header: the chunk id and its size.
const CHUNK_HEADER_BYTES: usize = 8;
/// Chunk id of the `ID3v2` chunk that lofty and Serato write.
const ID3_CHUNK_ID: &[u8; 4] = b"ID3 ";

/// Write the tag into an MP3 or AIFF file, replacing its existing `ID3v2` tag.
///
/// An empty tag removes the existing tag.
///
/// # Errors
///
/// Returns an error when the file cannot be read or written, the tag cannot be encoded,
/// or an AIFF file's chunks cannot be walked.
pub fn write_id3v2(path: &Path, mpeg: bool, tag: &Id3v2Tag) -> io::Result<()> {
    let written = replace_id3v2(&std::fs::read(path)?, mpeg, tag)?;
    std::fs::write(path, written)
}

/// Return MP3 or AIFF file contents with their `ID3v2` tag replaced, as [`write_id3v2`] writes them.
///
/// # Errors
///
/// Returns an error when the tag cannot be encoded or an AIFF file's chunks cannot be walked.
pub fn replace_id3v2(original: &[u8], mpeg: bool, tag: &Id3v2Tag) -> io::Result<Vec<u8>> {
    let tag = writable_tag(tag);
    let mut encoded = Vec::new();
    if !tag.is_empty() {
        tag.dump_to(&mut encoded, WriteOptions::default())
            .map_err(io::Error::other)?;
    }
    if mpeg {
        replace_mpeg_tag(original, &encoded)
    } else {
        replace_aiff_tag(original, &encoded)
    }
}

/// Return a copy of the tag with plain tag and frame flags, leaving out the encrypted frames.
fn writable_tag(tag: &Id3v2Tag) -> Id3v2Tag {
    let mut writable = Id3v2Tag::new();
    writable.set_flags(Id3v2TagFlags::default());
    for frame in tag.clone() {
        let flags = frame.flags();
        if flags.encryption.is_some() {
            continue;
        }
        let mut frame = frame;
        frame.set_flags(FrameFlags {
            tag_alter_preservation: flags.tag_alter_preservation,
            file_alter_preservation: flags.file_alter_preservation,
            ..FrameFlags::default()
        });
        writable.insert(frame);
    }
    writable
}

/// Return the MP3 file with its leading tag replaced by the encoded tag.
fn replace_mpeg_tag(original: &[u8], encoded: &[u8]) -> io::Result<Vec<u8>> {
    let audio = original
        .get(leading_tag_length(original)?..)
        .ok_or_else(|| invalid_data("Truncated ID3 tag"))?;
    let mut written = Vec::with_capacity(encoded.len() + audio.len());
    written.extend_from_slice(encoded);
    written.extend_from_slice(audio);
    Ok(written)
}

/// Return the length of the `ID3v2` tag that starts the bytes, footer included, or zero when there is none.
fn leading_tag_length(bytes: &[u8]) -> io::Result<usize> {
    let Some([i, d, three, _version, _revision, flags, size_0, size_1, size_2, size_3]) = bytes
        .get(..TAG_HEADER_BYTES)
        .and_then(|header| <[u8; TAG_HEADER_BYTES]>::try_from(header).ok())
    else {
        return Ok(0);
    };
    if [i, d, three] != *b"ID3" {
        return Ok(0);
    }
    let size = [size_0, size_1, size_2, size_3];
    if size.iter().any(|byte| byte & 0x80 != 0) {
        return Err(invalid_data("Invalid syncsafe ID3 tag size"));
    }
    let body = size
        .iter()
        .fold(0, |total, byte| (total << SYNCSAFE_BITS) | usize::from(*byte));
    let footer = if flags & FOOTER_FLAG == 0 { 0 } else { TAG_HEADER_BYTES };
    Ok(TAG_HEADER_BYTES + body + footer)
}

/// Return the AIFF file with its first `ID3 ` chunk replaced by the encoded tag and any other removed.
///
/// The tag is appended as a new last chunk when the file has none, and the FORM size is updated.
fn replace_aiff_tag(original: &[u8], encoded: &[u8]) -> io::Result<Vec<u8>> {
    let header = original
        .get(..FORM_HEADER_BYTES)
        .ok_or_else(|| invalid_data("Truncated AIFF header"))?;
    let (container_id, form_type) = header.split_at(CHUNK_ID_BYTES);
    let form_type = form_type.get(CHUNK_ID_BYTES..).unwrap_or_default();
    if container_id != b"FORM" || !matches!(form_type, b"AIFF" | b"AIFC") {
        return Err(invalid_data("Not an AIFF file"));
    }

    let mut written = Vec::with_capacity(original.len() + encoded.len() + CHUNK_HEADER_BYTES);
    written.extend_from_slice(header);
    let mut tag_written = false;
    for chunk in chunks(original)? {
        let bytes = original
            .get(chunk)
            .ok_or_else(|| invalid_data("Truncated AIFF chunk"))?;
        let is_tag = bytes
            .get(..CHUNK_ID_BYTES)
            .is_some_and(|id| id.eq_ignore_ascii_case(ID3_CHUNK_ID));
        if !is_tag {
            written.extend_from_slice(bytes);
            // Only a last chunk that is missing its pad byte has an odd length.
            if bytes.len() % 2 == 1 {
                written.push(0);
            }
        } else if !tag_written {
            push_tag_chunk(&mut written, encoded)?;
            tag_written = true;
        }
    }
    if !tag_written {
        push_tag_chunk(&mut written, encoded)?;
    }

    let form_size = u32::try_from(written.len() - CHUNK_HEADER_BYTES)
        .map_err(|_| invalid_data("AIFF file too large"))?
        .to_be_bytes();
    if let Some(size) = written.get_mut(CHUNK_ID_BYTES..CHUNK_HEADER_BYTES) {
        size.copy_from_slice(&form_size);
    }
    Ok(written)
}

/// Return the byte ranges of the chunks after the FORM header, each with its header and pad byte.
///
/// A missing pad byte after the last chunk and zero bytes after the last chunk are accepted,
/// and the zero bytes are left out.
fn chunks(bytes: &[u8]) -> io::Result<Vec<Range<usize>>> {
    let mut ranges = Vec::new();
    let mut position = FORM_HEADER_BYTES;
    while let Some(header) = bytes.get(position..position + CHUNK_HEADER_BYTES) {
        let size_bytes = header
            .get(CHUNK_ID_BYTES..)
            .and_then(|size| <[u8; 4]>::try_from(size).ok())
            .ok_or_else(|| invalid_data("Truncated AIFF chunk header"))?;
        let size = u32::from_be_bytes(size_bytes) as usize;
        let content_end = position + CHUNK_HEADER_BYTES + size;
        if content_end > bytes.len() {
            return Err(invalid_data("Truncated AIFF chunk"));
        }
        let end = (content_end + size % 2).min(bytes.len());
        ranges.push(position..end);
        position = end;
    }
    let trailing = bytes.get(position..).unwrap_or_default();
    if trailing.iter().any(|byte| *byte != 0) {
        return Err(invalid_data("Unexpected bytes after the last AIFF chunk"));
    }
    Ok(ranges)
}

/// Append an `ID3 ` chunk holding the encoded tag and its pad byte, or nothing for an empty tag.
fn push_tag_chunk(written: &mut Vec<u8>, encoded: &[u8]) -> io::Result<()> {
    if encoded.is_empty() {
        return Ok(());
    }
    let size = u32::try_from(encoded.len()).map_err(|_| invalid_data("ID3 tag too large"))?;
    written.extend_from_slice(ID3_CHUNK_ID);
    written.extend_from_slice(&size.to_be_bytes());
    written.extend_from_slice(encoded);
    if encoded.len() % 2 == 1 {
        written.push(0);
    }
    Ok(())
}

/// Create an invalid data error with the given message.
fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod test_id3_write {
    use std::borrow::Cow;

    use lofty::id3::v2::{BinaryFrame, Frame, FrameId};

    use super::*;
    use crate::id3_frames::{UnreadableFrame, read_id3v2_from_bytes};

    /// Return the bytes of a chunk with the given id and content, padded to an even length.
    fn chunk(id: [u8; 4], content: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.extend_from_slice(&u32::try_from(content.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(content);
        if content.len() % 2 == 1 {
            bytes.push(0);
        }
        bytes
    }

    /// Return an AIFF file holding the given chunks, with a matching FORM size.
    fn aiff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        let mut bytes = b"FORM".to_vec();
        bytes.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
        bytes.extend_from_slice(b"AIFF");
        bytes.extend(body);
        bytes
    }

    /// Return an `ID3v2.4` tag header with the given body size and flags.
    fn tag_header(size: u8, flags: u8) -> Vec<u8> {
        vec![b'I', b'D', b'3', 4, 0, flags, 0, 0, 0, size]
    }

    #[test]
    fn replaces_the_leading_mpeg_tag() {
        let mut original = tag_header(4, 0);
        original.extend_from_slice(b"oldtAUDIO");

        let written = replace_mpeg_tag(&original, b"NEW").unwrap();

        assert_eq!(written, b"NEWAUDIO");
    }

    #[test]
    fn replaces_an_mpeg_tag_with_its_footer() {
        let mut original = tag_header(2, FOOTER_FLAG);
        original.extend_from_slice(b"xx");
        original.extend_from_slice(b"3DI\x04\x00\x10\x00\x00\x00\x02");
        original.extend_from_slice(b"AUDIO");

        assert_eq!(replace_mpeg_tag(&original, b"NEW").unwrap(), b"NEWAUDIO");
    }

    #[test]
    fn prepends_a_tag_to_an_untagged_mpeg_file() {
        assert_eq!(replace_mpeg_tag(b"\xff\xfbAUDIO", b"NEW").unwrap(), b"NEW\xff\xfbAUDIO");
        assert_eq!(replace_mpeg_tag(b"AU", b"").unwrap(), b"AU");
    }

    #[test]
    fn rejects_a_truncated_mpeg_tag() {
        let original = tag_header(100, 0);
        assert!(replace_mpeg_tag(&original, b"NEW").is_err());
    }

    #[test]
    fn replaces_an_aiff_tag_chunk_that_is_longer_than_its_tag() {
        // The old chunk holds a five-byte tag and a stray byte, and the chunks after it must stay aligned.
        let original = aiff(&[
            chunk(*b"COMM", b"common"),
            chunk(*b"ID3 ", b"tag..\0"),
            chunk(*b"SSND", b"sound"),
        ]);

        let written = replace_aiff_tag(&original, b"NEW").unwrap();

        assert_eq!(
            written,
            aiff(&[
                chunk(*b"COMM", b"common"),
                chunk(*b"ID3 ", b"NEW"),
                chunk(*b"SSND", b"sound")
            ])
        );
    }

    #[test]
    fn appends_a_tag_chunk_and_removes_duplicates() {
        let untagged = aiff(&[chunk(*b"COMM", b"common"), chunk(*b"SSND", b"sound")]);
        assert_eq!(
            replace_aiff_tag(&untagged, b"NEW").unwrap(),
            aiff(&[
                chunk(*b"COMM", b"common"),
                chunk(*b"SSND", b"sound"),
                chunk(*b"ID3 ", b"NEW")
            ])
        );

        let duplicated = aiff(&[
            chunk(*b"id3 ", b"one"),
            chunk(*b"SSND", b"sound"),
            chunk(*b"ID3 ", b"two"),
        ]);
        assert_eq!(
            replace_aiff_tag(&duplicated, b"NEW!").unwrap(),
            aiff(&[chunk(*b"ID3 ", b"NEW!"), chunk(*b"SSND", b"sound")])
        );
    }

    #[test]
    fn removes_the_aiff_tag_chunk_for_an_empty_tag() {
        let original = aiff(&[chunk(*b"ID3 ", b"tag"), chunk(*b"SSND", b"sound")]);
        assert_eq!(
            replace_aiff_tag(&original, b"").unwrap(),
            aiff(&[chunk(*b"SSND", b"sound")])
        );
    }

    #[test]
    fn accepts_a_missing_last_pad_byte_and_trailing_zeros() {
        let mut original = aiff(&[chunk(*b"SSND", b"sound")]);
        original.pop();
        assert_eq!(
            replace_aiff_tag(&original, b"NEW").unwrap(),
            aiff(&[chunk(*b"SSND", b"sound"), chunk(*b"ID3 ", b"NEW")])
        );

        let mut padded = aiff(&[chunk(*b"SSND", b"sound!")]);
        padded.extend_from_slice(&[0, 0, 0]);
        assert_eq!(
            replace_aiff_tag(&padded, b"NEW").unwrap(),
            aiff(&[chunk(*b"SSND", b"sound!"), chunk(*b"ID3 ", b"NEW")])
        );
    }

    #[test]
    fn rejects_damaged_aiff_files() {
        assert!(replace_aiff_tag(b"RIFF\0\0\0\0WAVE", b"NEW").is_err());
        let mut truncated = aiff(&[chunk(*b"SSND", b"sound")]);
        truncated.truncate(truncated.len() - 3);
        assert!(replace_aiff_tag(&truncated, b"NEW").is_err());
        let mut trailing = aiff(&[chunk(*b"SSND", b"sound!")]);
        trailing.extend_from_slice(b"xy");
        assert!(replace_aiff_tag(&trailing, b"NEW").is_err());
    }

    #[test]
    fn writes_frames_read_with_grouping_and_length_flags_so_they_read_back() {
        let flagged = |id: &'static str, data: &[u8], flags: FrameFlags| {
            let mut frame = Frame::Binary(BinaryFrame::new(FrameId::Valid(Cow::Borrowed(id)), data.to_vec()));
            frame.set_flags(flags);
            frame
        };
        let mut tag = Id3v2Tag::new();
        tag.set_flags(Id3v2TagFlags {
            unsynchronisation: true,
            ..Id3v2TagFlags::default()
        });
        tag.insert(flagged(
            "PRIV",
            b"grouped\0data",
            FrameFlags {
                grouping_identity: Some(7),
                data_length_indicator: Some(12),
                unsynchronisation: true,
                ..FrameFlags::default()
            },
        ));
        tag.insert(flagged(
            "PRIV",
            b"encrypted\0data",
            FrameFlags {
                encryption: Some(0x81),
                data_length_indicator: Some(14),
                ..FrameFlags::default()
            },
        ));
        tag.insert(flagged("PRIV", b"plain\0data", FrameFlags::default()));

        let written = replace_id3v2(b"\xff\xfbAUDIO", true, &tag).unwrap();
        let reread = read_id3v2_from_bytes(&written, true).unwrap().unwrap();

        assert_eq!(reread.unreadable, Vec::<UnreadableFrame>::new());
        let owners: Vec<String> = reread
            .tag
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Private(private) => Some(private.owner.into_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(owners, ["grouped", "plain"]);
        assert!(written.ends_with(b"\xff\xfbAUDIO"));
    }
}

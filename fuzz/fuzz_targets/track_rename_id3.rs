//! Fuzz the frame by frame `ID3v2` reader and the tag writer of track-rename.
//!
//! The first byte selects MP3 or AIFF contents, and the rest is the file.
//! Reading arbitrary bytes must not panic,
//! and a tag with frames that was read must be found again after it is written back into the same contents.
//! A tag without unencrypted frames is written as no tag, since encrypted frames are left out,
//! and removing the old tag can leave arbitrary bytes at the start, so it is not read again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use track_rename::id3_frames::read_id3v2_from_bytes;
use track_rename::id3_write::replace_id3v2;

fuzz_target!(|data: &[u8]| {
    let Some((selector, contents)) = data.split_first() else {
        return;
    };
    let mpeg = selector % 2 == 0;
    let Ok(Some(read)) = read_id3v2_from_bytes(contents, mpeg) else {
        return;
    };
    let Ok(written) = replace_id3v2(contents, mpeg, &read.tag) else {
        return;
    };
    if !read.tag.into_iter().any(|frame| frame.flags().encryption.is_none()) {
        return;
    }
    let reread = read_id3v2_from_bytes(&written, mpeg).expect("a written tag can be walked");
    assert!(reread.is_some(), "a written tag is found again");
});

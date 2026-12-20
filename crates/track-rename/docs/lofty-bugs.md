# lofty Bugs

track-rename works around five problems in [lofty](https://github.com/Serial-ATA/lofty-rs) 0.26.0,
the latest release when they were found.
[`tags.md`](./tags.md) describes the workarounds.
Each problem has an issue report drafted below, ready to post to the lofty repository.
Every reproduction builds its file in memory or in the temporary directory, needs only `lofty = "=0.26.0"`,
and was run to produce the output shown.

| Problem                                                    | Seen in a DJ library of about 54 000 files     | Workaround                              |
|------------------------------------------------------------|------------------------------------------------|-----------------------------------------|
| A URL frame starting with a null ends the tag silently     | 164 artists, 185 titles, and 424 images lost   | `id3_frames` reads frame by frame       |
| One malformed frame fails the whole tag                    | 72 files unreadable                            | `id3_frames` reads frame by frame       |
| `Id3v2Tag::save_to_path` cannot identify an MP3 with a gap | A write failed in a sample of 563 files        | `id3_write` places the tag itself       |
| AIFF with a byte after its last chunk loses its tag        | A written tag was lost in the same sample      | `id3_write` places the tag itself       |
| An encrypted frame is written with a wrong size            | Found by fuzzing                               | `id3_write` leaves encrypted frames out |

Related issues that are already closed:
[#589](https://github.com/Serial-ATA/lofty-rs/issues/589) made `WFED` a URL frame.
Many taggers write `WFED` as a text frame, with a text encoding byte first,
so read as a URL frame its text starts with a null.
[#664](https://github.com/Serial-ATA/lofty-rs/issues/664)
fixed the same format detection problem for `TagType::remove_from_path` only.

The fork [Esgrove/lofty-rs](https://github.com/Esgrove/lofty-rs) fixes each problem on its own `fix/` branch,
with a test that fails without the fix, and the workspace uses the `esgrove` branch that combines them.
With the fork, lofty skips a malformed frame instead of failing the tag,
so `id3_frames` reads a frame again in strict mode when it decodes to nothing,
to find the frames that need a repair or are kept undecoded.

Not a lofty bug, but read the same way:
some taggers write `ID3v2.4` frame sizes as plain big-endian integers instead of the syncsafe sizes the standard requires.
lofty reads them as syncsafe, as the standard says, and loses the frames from the first size that does not fit.
`id3_frames` walks such a tag again with plain sizes, as [`tags.md`](./tags.md) describes.

## 1. A URL frame whose text starts with a null ends the tag silently

**Title:** ID3v2: frames after a URL frame whose text starts with a null are silently dropped

### Description

When the text of a URL link frame starts with a null byte,
`UrlLinkFrame::parse` stops at the null, and the rest of the frame content is never skipped.
The next frame header is then read from the middle of the URL.
In `BestAttempt` mode that header is not valid, so reading ends without an error,
and every later frame is lost.
`Strict` mode fails the whole read instead.

Many taggers write the `WFED` podcast frame as a text frame, with a text encoding byte first,
so since `WFED` is read as a URL frame (#589), frames like `\0www.example.com` are common.
Record pool downloads have them.
In a library of about 54 000 MP3 and AIFF files, this lost 164 artists, 185 titles, and 424 cover images.

`ParsedFrame::read` in `lofty/src/id3/v2/frame/read.rs` restricts the reader to the frame content with `take(size)`,
but `parse_frame` only skips the content when the parser returns `None`.
Skipping whatever the content parser leaves unread, after every frame, would fix this for every frame type.

### Reproduction

```rust
use std::io::Cursor;

use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::AudioFile;
use lofty::mpeg::MpegFile;
use lofty::prelude::Accessor;

/// An ID3v2.3 frame with no flags.
fn frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut frame = id.to_vec();
    frame.extend((body.len() as u32).to_be_bytes());
    frame.extend([0, 0]);
    frame.extend(body);
    frame
}

/// An ID3v2.3 tag with the given frames, followed by a few silent MPEG-1 Layer III frames.
fn mp3(frames: &[Vec<u8>]) -> Vec<u8> {
    let body = frames.concat();
    let mut file = b"ID3\x03\x00\x00".to_vec();
    file.extend([21, 14, 7, 0].map(|shift| ((body.len() >> shift) & 0x7f) as u8));
    file.extend(body);
    for _ in 0..8 {
        file.extend([0xFF, 0xFB, 0x90, 0x00]);
        file.extend([0; 413]);
    }
    file
}

/// Return the error and its sources joined with ": ".
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        message = format!("{message}: {inner}");
        source = inner.source();
    }
    message
}

fn main() {
    let file = mp3(&[
        frame(b"WOAR", b"\0https://example.com"),
        frame(b"TPE1", b"\0Artist"),
        frame(b"TIT2", b"\0Title"),
    ]);
    for mode in [ParsingMode::Strict, ParsingMode::BestAttempt] {
        let options = ParseOptions::new().parsing_mode(mode);
        match MpegFile::read_from(&mut Cursor::new(&file), options) {
            Ok(mpeg) => {
                let tag = mpeg.id3v2().expect("the file has a tag");
                println!("{mode:?}: {} frame(s), artist {:?}, title {:?}", tag.len(), tag.artist(), tag.title());
            }
            Err(error) => println!("{mode:?}: {}", chain(&error)),
        }
    }
}
```

Output:

```text
Strict: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse a frame: failed to parse a frame ID: 0x[68, 74, 74, 70]
BestAttempt: 1 frame(s), artist None, title None
```

The frame ID that fails is `http`, from the middle of the URL frame.

### Expected

All three frames are read, and the artist and title are `Artist` and `Title`.

## 2. One malformed frame fails the whole tag

**Title:** ID3v2: a single malformed frame fails the whole tag in `BestAttempt` and `Relaxed` modes

### Description

When the content of one frame cannot be parsed, reading the tag fails, and with it the whole file.
This happens in `BestAttempt`, the default mode, and for many frame types in `Relaxed` mode too.
The other frames of the tag are fine, and their sizes are known, so they could still be read.

Real files have frames like these.
In a library of about 54 000 files, 72 files had one:
`TDRL` dates holding the web address of the download site, `TYER` holding "19.4.2016",
truncated `POPM` frames, and `RVA2` frames with an invalid channel type.

`read_all_frames_into_list` in `lofty/src/id3/v2/read.rs` returns the error of `ParsedFrame::read` with `?`.
Outside `Strict` mode, skipping a frame whose content fails to parse, with a warning,
would keep the rest of the tag.
That needs the rest of the frame to be skipped too, as issue 1 describes.

### Reproduction

```rust
use std::io::Cursor;

use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::AudioFile;
use lofty::mpeg::MpegFile;

/// An ID3v2.3 frame with no flags.
fn frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut frame = id.to_vec();
    frame.extend((body.len() as u32).to_be_bytes());
    frame.extend([0, 0]);
    frame.extend(body);
    frame
}

/// An ID3v2.3 tag with the given frames, followed by a few silent MPEG-1 Layer III frames.
fn mp3(frames: &[Vec<u8>]) -> Vec<u8> {
    let body = frames.concat();
    let mut file = b"ID3\x03\x00\x00".to_vec();
    file.extend([21, 14, 7, 0].map(|shift| ((body.len() >> shift) & 0x7f) as u8));
    file.extend(body);
    for _ in 0..8 {
        file.extend([0xFF, 0xFB, 0x90, 0x00]);
        file.extend([0; 413]);
    }
    file
}

/// Return the error and its sources joined with ": ".
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        message = format!("{message}: {inner}");
        source = inner.source();
    }
    message
}

fn main() {
    let malformed = [
        ("COMM with an unknown text encoding", frame(b"COMM", b"\x07engbroken\0comment")),
        ("TDRL holding a web address", frame(b"TDRL", b"\0www.example.com")),
        ("RVA2 with an invalid channel type", frame(b"RVA2", b"\0\x10\0\0\0\0\0\0\0\0")),
    ];
    for (name, bad_frame) in malformed {
        let file = mp3(&[frame(b"TPE1", b"\0Artist"), bad_frame, frame(b"TIT2", b"\0Title")]);
        for mode in [ParsingMode::BestAttempt, ParsingMode::Relaxed] {
            let options = ParseOptions::new().parsing_mode(mode);
            let result = MpegFile::read_from(&mut Cursor::new(&file), options);
            println!("{name}, {mode:?}: {}", result.map_or_else(|error| chain(&error), |_| String::from("read")));
        }
    }
}
```

Output:

```text
COMM with an unknown text encoding, BestAttempt: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse frame 'COMM': ID3v2 frame specifies invalid text encoding
COMM with an unknown text encoding, Relaxed: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse frame 'COMM': ID3v2 frame specifies invalid text encoding
TDRL holding a web address, BestAttempt: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse frame 'TDRL': unexpected character 'w'
TDRL holding a web address, Relaxed: read
RVA2 with an invalid channel type, BestAttempt: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse frame 'RVA2': failed to fill whole buffer
RVA2 with an invalid channel type, Relaxed: failed to parse Mpeg file: failed to parse Id3v2 tag: failed to parse frame 'RVA2': encountered invalid channel type in RVA2 frame
```

### Expected

In `BestAttempt` and `Relaxed` modes the file is read,
the malformed frame is skipped or kept as a binary frame,
and the artist and title are `Artist` and `Title`.

## 3. `Id3v2Tag::save_to_path` cannot identify an MP3 with a gap after the tag

**Title:** `Id3v2Tag::save_to_path` fails with "no format could be determined" on an MP3 that `read_from_path` reads

### Description

This is the problem of #664 for tag writes.
When more than 1022 zero bytes separate the ID3v2 tag from the first MPEG frame,
`lofty::read_from_path` reads the file, but `Id3v2Tag::save_to_path` refuses to write to it.
The write goes through `VerifiedFile::new` in `lofty/src/util/io.rs`,
which guesses the file type from its content with the default limit of junk bytes,
while the read guesses it from the extension.
`WriteOptions` has no way to raise the limit.

Taggers that reserve room for a later tag write leave such gaps.
A file in a sample of 563 from a DJ library had one.

### Reproduction

```rust
use lofty::config::WriteOptions;
use lofty::id3::v2::Id3v2Tag;
use lofty::prelude::{Accessor, TagExt};

/// An empty ID3v2.3 tag, `gap` zero bytes, and a few silent MPEG-1 Layer III frames.
fn mp3(gap: usize) -> Vec<u8> {
    let mut file = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
    file.extend(vec![0; gap]);
    for _ in 0..8 {
        file.extend([0xFF, 0xFB, 0x90, 0x00]);
        file.extend([0; 413]);
    }
    file
}

/// Return the error and its sources joined with ": ".
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        message = format!("{message}: {inner}");
        source = inner.source();
    }
    message
}

fn main() {
    for gap in [1022, 1023] {
        let path = std::env::temp_dir().join(format!("lofty-gap-{gap}.mp3"));
        std::fs::write(&path, mp3(gap)).unwrap();
        let read = lofty::read_from_path(&path).map(|_| "ok").map_err(|error| chain(&error));
        let mut tag = Id3v2Tag::new();
        tag.set_title(String::from("Title"));
        let saved = tag.save_to_path(&path, WriteOptions::default()).map_err(|error| chain(&error));
        println!("gap {gap}: read_from_path {read:?}, Id3v2Tag::save_to_path {saved:?}");
    }
}
```

Output:

```text
gap 1022: read_from_path Ok("ok"), Id3v2Tag::save_to_path Ok(())
gap 1023: read_from_path Ok("ok"), Id3v2Tag::save_to_path Err("failed to write to file: failed to parse file: no format could be determined from the provided file")
```

### Expected

A file that reads as MPEG can be written as MPEG.

## 4. AIFF with a byte after its last chunk loses its tag on write

**Title:** AIFF: writing an ID3v2 tag misaligns the new chunk when a byte follows the last chunk

### Description

Some AIFF files end with one stray byte after their last chunk, and their FORM size counts it.
When such a file's last chunk is the `ID3 ` chunk,
writing a tag leaves the stray byte where it was, between the audio chunk and the new `ID3 ` chunk.
The new chunk then starts one byte out of alignment,
so neither lofty nor other readers find the tag, and the chunk list after the audio is unreadable.
lofty's own read of the written file returns no tag.

The tag does not end the stream in such a file,
so the write appears to take the rewrite path of `write_to_chunk_file` in `lofty/src/id3/v2/write/chunk_file.rs`,
which keeps the stray byte.

### Reproduction

```rust
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile;
use lofty::iff::aiff::AiffFile;
use lofty::prelude::{Accessor, TagExt};

/// An AIFF chunk, padded to an even length.
fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut chunk = id.to_vec();
    chunk.extend((body.len() as u32).to_be_bytes());
    chunk.extend(body);
    if body.len() % 2 == 1 {
        chunk.push(0);
    }
    chunk
}

/// The chunk ids and sizes of an AIFF file.
fn chunks(file: &[u8]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut position = 12;
    while position + 8 <= file.len() {
        let size = u32::from_be_bytes(file[position + 4..position + 8].try_into().unwrap()) as usize;
        chunks.push(format!("{:?} {size}", String::from_utf8_lossy(&file[position..position + 4])));
        position += 8 + size + size % 2;
    }
    chunks
}

fn main() {
    // Mono, 4 sample frames, 16 bits, 44.1 kHz.
    let comm = [0, 1, 0, 0, 0, 4, 0, 16, 0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0];
    let ssnd = [0; 16];
    let id3 = b"ID3\x04\x00\x00\x00\x00\x00\x11TPE1\x00\x00\x00\x07\x00\x00\x00Artist";
    let mut form = b"AIFF".to_vec();
    form.extend(chunk(b"COMM", &comm));
    form.extend(chunk(b"SSND", &ssnd));
    form.extend(chunk(b"ID3 ", id3));
    // One zero byte after the last chunk, counted in the FORM size.
    form.push(0);
    let mut file = b"FORM".to_vec();
    file.extend((form.len() as u32).to_be_bytes());
    file.extend(form);
    let path = std::env::temp_dir().join("lofty-trailing-byte.aiff");
    std::fs::write(&path, &file).unwrap();
    println!("before: {:?}", chunks(&file));

    let aiff = AiffFile::read_from(&mut std::fs::File::open(&path).unwrap(), ParseOptions::new()).unwrap();
    let mut tag = aiff.id3v2().unwrap().clone();
    tag.set_title(String::from("Title"));
    tag.save_to_path(&path, WriteOptions::default()).unwrap();

    println!("after:  {:?}", chunks(&std::fs::read(&path).unwrap()));
    let aiff = AiffFile::read_from(&mut std::fs::File::open(&path).unwrap(), ParseOptions::new()).unwrap();
    println!("title after writing: {:?}", aiff.id3v2().and_then(|tag| tag.title().map(|title| title.into_owned())));
}
```

Output:

```text
before: ["\"COMM\" 18", "\"SSND\" 16", "\"ID3 \" 27"]
after:  ["\"COMM\" 18", "\"SSND\" 16", "\"\\0ID3\" 536870916"]
title after writing: None
```

### Expected

The new `ID3 ` chunk starts on an even offset right after the previous chunk,
and the written title reads back as `Title`.

## 5. An encrypted frame is written with a wrong size

**Title:** ID3v2.4: writing a frame with grouping identity and encryption corrupts the frames after it

### Description

The ID3v2.4 specification orders the bytes that frame flags add after the frame header in the order of the flags:
the group symbol, the encryption method, then the data length.
Reading such a frame, lofty takes the first byte as the encryption method and the second as the group symbol.
Writing it back, lofty writes the data length, then the encryption method, and leaves out the group symbol.
The frame size covers only the method and the data, not the 4 data length bytes,
so the next frame header is read from inside the frame, and the frames after it are lost.

A frame with only the data length indicator, or with grouping and the data length indicator, is written correctly.
Fuzzing track-rename's tag reading and writing found this.

### Reproduction

```rust
use std::io::Cursor;

use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::AudioFile;
use lofty::mpeg::MpegFile;
use lofty::prelude::{Accessor, TagExt};

/// An ID3v2.4 tag with the given frames, followed by a few silent MPEG-1 Layer III frames.
fn mp3(frames: &[u8]) -> Vec<u8> {
    let mut file = b"ID3\x04\x00\x00".to_vec();
    file.extend([21, 14, 7, 0].map(|shift| ((frames.len() >> shift) & 0x7f) as u8));
    file.extend(frames);
    for _ in 0..8 {
        file.extend([0xFF, 0xFB, 0x90, 0x00]);
        file.extend([0; 413]);
    }
    file
}

fn main() {
    let frames: &[u8] = &[
        // PRIV, size 16, format flags 0x45: grouping identity, encryption, data length indicator.
        b'P', b'R', b'I', b'V', 0, 0, 0, 16, 0, 0x45,
        // Group symbol 0x81, encryption method 0x80, data length 10, then the 10 encrypted bytes.
        0x81, 0x80, 0, 0, 0, 10, b'o', b'w', b'n', b'e', b'r', 0, b'd', b'a', b't', b'a',
        // TIT2 "Title".
        b'T', b'I', b'T', b'2', 0, 0, 0, 6, 0, 0, 0, b'T', b'i', b't', b'l', b'e',
    ];
    let tag = MpegFile::read_from(&mut Cursor::new(mp3(frames)), ParseOptions::new())
        .unwrap()
        .id3v2()
        .unwrap()
        .clone();
    let private = (&tag).into_iter().next().unwrap().clone();
    println!("read: {} frames, title {:?}", tag.len(), tag.title());
    println!("PRIV grouping {:?}, encryption {:?}", private.flags().grouping_identity, private.flags().encryption);

    let mut written = Vec::new();
    tag.dump_to(&mut written, WriteOptions::default().preferred_padding(0)).unwrap();
    println!("written frames: {:02x?}", &written[10..]);
    let reread = MpegFile::read_from(&mut Cursor::new(mp3(&written[10..])), ParseOptions::new()).unwrap();
    let reread = reread.id3v2().unwrap();
    println!("read back: {} frames, title {:?}", reread.len(), reread.title());
}
```

Output:

```text
read: 2 frames, title Some("Title")
PRIV grouping Some(128), encryption Some(129)
written frames: [50, 52, 49, 56, 00, 00, 00, 0b, 00, 45, 00, 00, 00, 0a, 81, 6f, 77, 6e, 65, 72, 00, 64, 61, 74, 61, 54, 49, 54, 32, 00, 00, 00, 06, 00, 00, 00, 54, 69, 74, 6c, 65]
read back: 1 frames, title None
```

The written `PRIV` frame declares 11 bytes (`0b`) but holds 15:
the data length `00 00 00 0a`, the method `81`, and the 10 data bytes.

### Expected

The group symbol is read as 0x81 and the encryption method as 0x80.
The frame is written back as it was read, with a size of 16,
and the title reads back as `Title`.

# Reading And Writing Tags

track-rename reads and writes tags with [lofty](https://github.com/Serial-ATA/lofty-rs).
MP3 and AIFF files keep their tags in `ID3v2`, FLAC files in Vorbis comments, and M4A files in an MP4 `ilst` atom.
`src/tags.rs` holds them in the `FileTags` enum, with one variant for each of these tag types,
and reads and writes artist, title, album, and genre through lofty's `Accessor` trait.
Every other frame, comment, and atom is kept as it was read.

FLAC and M4A tags go through lofty's own file readers and writers.
`ID3v2` tags do not, because lofty's whole-file handling fails on files that other tools read and write.
`src/id3_frames.rs` reads them and `src/id3_write.rs` writes them,
with lofty decoding and encoding the frames themselves.

## Reading ID3 Tags

lofty reads an `ID3v2` tag as a whole, which fails in two ways on real files:

- **One bad frame rejects the whole tag.**
  A content error in a frame type lofty parses fails the read in every parsing mode.
  Examples are a `COMM` frame with an unknown text encoding, a `TDRL` date that holds a web address,
  and a truncated `POPM` or `RVA2` frame.
- **One short frame silently ends the tag.**
  When a frame's content ends before its declared size, lofty reads the rest of that frame as the next frame header,
  finds no valid header, and stops without an error.
  A `WFED` URL frame whose text starts with a null byte does this,
  and every frame after it is lost, often including the artist, title, and cover art.

[`lofty-bugs.md`](./lofty-bugs.md) describes these and the write problems below, with reports drafted for lofty.

`id3_frames` avoids both by walking the raw tag one frame at a time using only the frame sizes.
It handles `ID3v2.2` to `ID3v2.4`, extended headers, and the tag-wide unsynchronisation of `ID3v2.3`.
Some taggers write `ID3v2.4` frame sizes as plain big-endian integers, like `ID3v2.3`, instead of syncsafe ones.
Such a size is rejected as syncsafe when one of its bytes has the high bit set,
or it misaligns the walk, so the next frame id is not four characters of "A" to "Z" and "0" to "9".
The walk then reads the tag again with plain sizes,
and uses that reading only when it reaches the padding or the end of the tag with valid frame ids.
Each frame of such a tag is decoded with its size rewritten as syncsafe, the way lofty reads `ID3v2.4`,
and the tag is written back with syncsafe sizes.
Each frame is decoded on its own, wrapped in a minimal tag with the original header,
so lofty's verdict on one frame cannot affect another.

A frame lofty rejects is repaired when its content is clearly wrong, which `id3_repair` decides:

- A date frame whose text holds exactly one year from 1900 to 2100 is replaced with a valid date,
  keeping the month and day when their order is unambiguous.
  "19.4.2016" in `TYER` becomes the `TDRC` date 2016-04-19, and "2010 08/04/2010" becomes 2010.
- A date frame without a single year, such as a `TDRL` holding "www.PromoTorrents.com", is removed.
  So is a date frame that would replace a valid date frame the tag already has.
- An `RVA2` relative volume adjustment frame that lofty cannot parse is removed,
  since no player can apply it either.

trackrename writes the tags of a file with repaired frames even when its other tags are already formatted,
and shows the repairs with its tag changes.

Any other rejected frame is kept undecoded, as a binary frame holding its body,
so writing the tag back leaves it unchanged.
Frames that are compressed, encrypted, or otherwise transformed, and frames of `ID3v2.2` tags, cannot be kept that way,
and are left out.
`FileTags::read` reports every frame lofty rejected and what was done with it.

An MP3 tag must start the file, and an AIFF tag is read from its `ID3 ` chunk.
When the raw tag cannot be walked, for example because a frame size runs past the end of the tag,
lofty's whole-file read gets its chance and may still recover the frames before the damage.
That read can lose the frames after the damage, so it is reported with the file name,
and trackrename neither writes the tag nor renames the file.
It counts the file as unreadable in its summary and lists it in the failed files log of `--log`.
trackprint still prints the frames that were recovered.

Reading only the tag is also much faster than lofty's whole-file read, which scans the audio as well.

## Writing ID3 Tags

lofty encodes the tag, and `id3_write` puts the bytes in place itself.
lofty's file writers fail on two kinds of files that occur in DJ libraries:

- An MP3 whose tag is followed by zeros before the first audio frame.
  lofty cannot identify the file type from its content, and refuses to write.
- An AIFF with a stray byte after its last chunk, counted in the FORM size.
  lofty writes the new `ID3 ` chunk after that byte, one byte out of alignment,
  so neither lofty nor other readers find the tag again.

An MP3 tag replaces the tag at the start of the file.
An AIFF tag replaces the first `ID3 ` chunk with a correctly padded chunk, other `ID3 ` chunks are removed,
the tag is appended when the file has none, and the FORM size is updated.
Every other byte of the file is kept.
Tags are always written as `ID3v2.4`.

The frames are written without the grouping, compression, unsynchronisation, and data length flags they were read with,
since lofty has already decoded their contents.
Encrypted frames are left out, because nothing can decode them,
and lofty writes them with a frame size that leaves out their data length bytes, which corrupts the frames after them.

All formats are written to a staged copy next to the file, which replaces the original only after the write succeeds.

## Differences From rust-id3

track-rename read `ID3v2` tags with a fork of rust-id3 and FLAC with metaflac before the switch to lofty.
Reading a DJ library of about 54 000 files with both showed these differences:

- Files where lofty alone lost frames after a `WFED` frame read completely with the frame walk.
- Frames rust-id3 tolerated but lofty rejects are kept undecoded, so files keep them after a write.
- A file can hold several cover images of the same picture type.
  rust-id3 kept one of them, and lofty keeps all of them.
- rust-id3 dropped some `GEOB` frames of a few files, which lofty reads.
- lofty strips a stray byte order mark from text.
- A genre with several values reads as "Pop / Pop" instead of "Pop Pop".
- `ID3v2.3` frames are converted to `ID3v2.4` when read, for example `TYER` becomes `TDRC`.
  A `TYER` value that is not a valid date is kept as an undecoded `TYER` frame.

Writing the tags of 563 sampled library files back with their own values kept every other frame and the audio bytes,
and ffmpeg read every written file.

## M4A

M4A files hold AAC or ALAC audio with an `ilst` atom of iTunes-style metadata.
Artist, title, album, and genre are the `©ART`, `©nam`, `©alb`, and `©gen` atoms.
lofty converts an old numeric `gnre` genre atom to `©gen` when reading.
track-rename reads no Serato data from M4A files,
since Serato keeps it there in freeform atoms that `cli-tools-serato` does not parse.

## Tests

- `tests/test_tag_read_write.rs` reads and writes every fixture in every format.
- `tests/test_tag_roundtrip.rs` covers the rejected and short frames, large binary frames, and repeated writes.
- `src/id3_write.rs` tests the MP3 and AIFF tag placement on generated files.
- The `track_rename_id3` fuzz target reads arbitrary MP3 and AIFF contents frame by frame,
  writes the tag back, and checks that it is found again.

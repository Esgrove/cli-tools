# NTFS capture fixtures

Real output buffers of the NTFS ioctls that `filefindd` parses,
captured read-only with administrator rights on a Windows 11 machine with media drives and mapped network shares.
`src/test_fixtures.rs` loads them for the tests in `src/mft.rs`, `src/usn.rs`, and `src/daemon.rs`,
so the parsing, path resolution, and the handling of moved media files
and folders run against real data without administrator rights.
The media move and `TeraCopy` fixtures are named in `src/test_fixtures/replay.rs`,
since only the Windows replay tests in `src/daemon/` use them.

## Regenerating

The Python scripts in `capture/` make these files, using only the standard library.
`capture/fixtures.toml` lists every fixture with the capture and the selection it is built from.
Run them from an administrator shell on Windows with [uv](https://docs.astral.sh/uv/):

```shell
cd crates/filefind-daemon/tests/fixtures/capture
# Read-only captures, written to the ignored captures directory
uv run --script usn_capture.py info G captures/info_G.bin
uv run --script usn_capture.py enumerate G captures/enum_G.bin
uv run --script usn_capture.py journal G captures/usn_G.bin
uv run --script usn_capture.py journal C captures/usn_C_v3.bin --max-version 3
# Watcher events of shares while files are moved, from the repository root, for 15 minutes
cargo run --example watch_capture -- --output crates/filefind-daemon/tests/fixtures/capture/captures/watch.jsonl --seconds 900 Z:\DATA
# Report same-drive and cross-drive moves to choose selections from
uv run --script find_moves.py --captures captures G M S
# Build every fixture, or only some with --only
uv run --script build_fixtures.py --captures captures --only usn_m_video_moves.bin
```

- `usn_capture.py` opens a volume with read access only,
  and calls only the volume data, journal query, MFT enumeration, and journal read ioctls.
- `find_moves.py` prints file references and counts, never names.
- `build_fixtures.py` writes the fixtures next to this file with every name sanitized as described below.
- `ntfs_records.py` and `sanitize.py` hold the record parsing and the name replacement they share.

The selections in `fixtures.toml` belong to the captures of 2026-11-29.
The six media move files were rebuilt from fresh captures of the same drives with the scripts.
The journal reads of the system drive cannot be rebuilt, since its journal holds only about 20 minutes of changes,
so new captures need new selections.
Capture files hold real file names, so delete the `captures` directory after building.
Check the scripts with `uv run --frozen ruff format`, `uv run --frozen ruff check`, and `uv run --frozen ty check`
from the repository root, or with `cargo run --bin xtask -- python-checks`.

## Format

Each `.bin` file is a sequence of buffers.
Every buffer is stored as its little-endian `u32` byte length followed by the bytes `DeviceIoControl` returned:
an 8-byte header and the packed records.

## Media move files

| File                                | Source                                | Contents                                                                                   |
|-------------------------------------|---------------------------------------|--------------------------------------------------------------------------------------------|
| `mft_enum_g_photos.bin`             | `FSCTL_ENUM_USN_DATA` on a photo drive | 302 records: two photo folders with 2 subfolders and 145 photos each, and the recycle bin |
| `mft_enum_m_videos.bin`             | `FSCTL_ENUM_USN_DATA` on a video drive | 91 records: a folder of 85 videos, a video file, and the folders they move between       |
| `usn_g_photo_folder_move.bin`       | `FSCTL_READ_USN_JOURNAL` on the photo drive | 17 records: both photo folders moved up out of a wrapper folder, the wrapper recycled and later deleted |
| `usn_m_video_moves.bin`             | `FSCTL_READ_USN_JOURNAL` on the video drive | 18 records: the video folder moved three times, the video file moved and renamed twice |
| `usn_s_photo_folder_copy_in.bin`    | `FSCTL_READ_USN_JOURNAL` on a second drive  | 1831 records: a nested photo folder of 2 subfolders, 386 photos, and 2 videos copied in |
| `usn_g_photo_folder_delete_out.bin` | `FSCTL_READ_USN_JOURNAL` on the photo drive | 391 records: the same photo folder deleted from the photo drive after the copy   |

The journal records of a move are every record of the moved references in their journal order,
repacked into buffers of at most 64 KiB whose header is the USN after their last record.
The cross-drive move is a copy followed by a delete, as every move between volumes is:
on the destination each photo is created, extended, given its original timestamps, and closed,
and the source deletes follow about five minutes later, the contents before their folders.

## TeraCopy moves and rename batches

Videos moved with `TeraCopy` between two local drives and a Samba share,
and renamed in batches on a local drive and on the share, captured the same evening.

| File                                | Source                                  | Contents                                                                  |
|-------------------------------------|-----------------------------------------|---------------------------------------------------------------------------|
| `usn_s_videos_moved_to_g.bin`       | `FSCTL_READ_USN_JOURNAL` on the second drive | 106 records: 35 videos deleted after their copy to the photo drive   |
| `usn_g_videos_moved_from_s.bin`     | `FSCTL_READ_USN_JOURNAL` on the photo drive  | 226 records: the same videos copied in                               |
| `usn_s_videos_moved_to_z.bin`       | `FSCTL_READ_USN_JOURNAL` on the second drive | 103 records: 23 videos deleted after their copy to the share         |
| `watch_z_videos_moved_from_s.jsonl` | `watch_capture` on the share            | 173 events: the same videos created and written on the share             |
| `watch_z_renames.jsonl`             | `watch_capture` on the share            | 400 consecutive events of a batch of in-place renames, with a folder renamed only in letter case |
| `usn_s_video_renames.bin`           | `FSCTL_READ_USN_JOURNAL` on the second drive | 129 records: 40 videos renamed within their folders, many three times |

`TeraCopy` creates each copy under its final name, writes it, sets its timestamps,
and on the second drive also writes an alternate data stream, before it deletes the source.
NTFS reuses the MFT record of each deleted source at once for the next file copied onto that drive,
so the delete and the create of one reference often land in the same journal read.
The watcher files are JSON lines of the `watch_capture` example, one event per line,
with the time in milliseconds after the first event, the event kind, and the paths.
A Samba share of a second NAS, mapped as another drive letter,
rejected change notifications with Win32 error 58, so it has no watcher capture.

## Journal and enumeration files

| File                             | Source                                       | Contents                                                                    |
|----------------------------------|----------------------------------------------|-----------------------------------------------------------------------------|
| `mft_enum_c.bin`                 | `FSCTL_ENUM_USN_DATA` on the system drive    | 297 records in 1 buffer                                                     |
| `mft_enum_d.bin`                 | `FSCTL_ENUM_USN_DATA` on a data drive        | 121 records in 1 buffer                                                     |
| `usn_journal_c_v2.bin`           | `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V0` | Two consecutive reads, 1115 `USN_RECORD_V2` records             |
| `usn_journal_c_v3.bin`           | `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V1` | One read with versions 2 to 3, 519 `USN_RECORD_V3` records      |
| `usn_journal_n_tail.bin`         | `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V0` | The last two reads of a data drive journal, ending with a header-only buffer |
| `usn_journal_c_nested.bin`       | `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V0` | One read with a directory renamed, emptied, and deleted, and its references reused |
| `usn_journal_c_posix_delete.bin` | `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V0` | One read with a directory deleted twice through `$Extend\$Deleted` |
| `usn_journal_info.bin`           | `FSCTL_QUERY_USN_JOURNAL` on eight volumes   | One 80-byte `USN_JOURNAL_DATA_V2` per volume                                |

These journal reads are unmodified, so their headers, boundaries, and record order are exactly what the kernel returned.
The MFT enumeration buffers hold a selection of real records in enumeration order,
repacked into buffers of at most 64 KiB whose header is the next start reference after the last record.

## Covered cases

- Photo folders nested two and three levels deep, moved within a drive, to another local drive,
  between a local drive and a network share, within a share, and between shares.
- A video folder moved back and forth between folders, and a video file moved and then renamed in place.
- A wrapper folder sent to the recycle bin after its contents moved out,
  and its permanent delete when the bin is emptied.
- MFT references reused for new files right after their entries are deleted.
- `$Extend\$RmMetadata` and the entries of `$Extend\$Deleted`, whose parents (references 11 and 29) are never enumerated.
- `C:\$Recycle.Bin` and the uppercase `D:\$RECYCLE.BIN` with their contents.
- Junctions and other reparse points, cloud file placeholders, sparse, hidden, and system files, and 8.3 style names.
- Names with supplementary plane characters, a name with unpaired surrogates, and a 211 code unit name.
- File references with nonzero sequence numbers in the high 16 bits.
- Journal creates, deletes, rename pairs, data and basic info changes, hard link changes, and close records.
- `USN_RECORD_V3` records, whose USNs advance by the stored version 2 record length,
  16 bytes less than the version 3 record length.
- POSIX semantics deletes, which rename an entry into `$Extend\$Deleted` before the delete record.
- Journals whose lowest valid USN stays zero while records below the first USN are already purged.

The network share scenarios replay watcher events built from the captured trees,
since a share has no journal to capture.

## Sanitizing

Every record is byte for byte as captured, except its file name.
Names are replaced in place with code units of the same class,
ASCII letters and digits with random ones, other characters with characters from the same script,
and surrogate pairs with emoji, so record lengths, offsets, and padding are unchanged.
Extensions, punctuation, and unpaired surrogates are kept.
In the media files every original name maps to one unique replacement,
so a name stays the same across drives and between the journal and the enumeration,
and two names in one folder never collide.
`Data`, `Convert`, `$RECYCLE.BIN`, and the `S-1-5-21-` prefix of security identifiers are kept as captured.
In the system and data drive files, names of public Windows locations and NTFS metadata are kept,
and recycle bin `$R` and `$I` names keep only that prefix and their extension.

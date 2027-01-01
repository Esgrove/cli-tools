# Track Rename

Format the artist and title tags of audio files and rename the files to match.
If tag data is missing, the artist and title come from the file name.
MP3 and AIFF files use ID3 tags, FLAC files use Vorbis comments, and M4A files use iTunes-style MP4 tags.
Tags are read and written with [lofty](https://github.com/Serial-ATA/lofty-rs),
and [`docs/tags.md`](./docs/tags.md) describes how ID3 tags stay readable when lofty would reject or cut them short.

The crate builds three binaries:

- `trackrename` formats the tags and renames the files,
  and with `--convert` converts the MP3 files it cannot read to AIFF with [ffmpeg](https://ffmpeg.org/).
- `trackprint` prints the tags of audio files, including the parsed Serato tags and the Serato waveform overview.
- `crateprint` prints Serato `.crate` files.

The Serato tag parsers come from the [`cli-tools-serato`](../serato) crate.
The formatting rules are in [`src/formatting.rs`](./src/formatting.rs),
and [`tests/test_formatting.rs`](./tests/test_formatting.rs) shows examples of them.
The literal and regex rule tables run through [`src/substitutions.rs`](./src/substitutions.rs),
which finds the rules that match a name with one scan and applies only those, in their written order.
One formatting pass gives the final result for real names,
and a name is formatted again until it no longer changes as a guarantee for unusual input.
[`docs/`](./docs) holds the notes on tag reading and writing, the lofty bugs worked around with drafted reports,
and the Serato overview format.

## Run state

trackrename stores the modified time and the formatter version of each processed file
in the `track_rename_tracks` table of the shared `cli-tools.redb` database (overridable with `CLI_TOOLS_DB`),
and skips the files that have not changed since the last run with the same version.
`--no-state` processes every file.
A file whose modified time differs from the stored one in either direction is processed again,
and renaming or converting a file removes the stored state of its old path.
Duplicate tracks are collected into a `Duplicates` crate in the Serato Subcrates directory,
`~/Music/_Serato_/Subcrates` when it exists, overridable with `CLI_TOOLS_SERATO_SUBCRATES`.
An empty value turns the directory off, so no crate is written.
`--print` shows the changes without making them:
it renames, converts, and writes no file and no crate, and only writes the genre and failed files logs it was asked for.
`--convert` asks before converting an MP3 unless `--force` is given, since the MP3 goes to the trash afterwards.
On a Windows network drive, which has no trash, the MP3 is deleted instead.
A conversion that fails leaves no AIFF file behind.
Completed renames, and the MP3 files that `--convert` replaces with AIFF files,
are queued for an existing filefind index after each run, like in the other renaming tools.

## File handling

Tracks are collected recursively, skipping hidden and system directories unless the given root is one.
A formatted file name that is invalid on any platform, such as a name Windows reserves like "CON",
is refused on every platform, since music libraries are often synced between computers.
Renames go through the collision aware rename of `cli-tools-common`,
and crate files and logs are written atomically.
trackrename takes none of the file locks that other tools in this repository hold on the files they work on,
so do not run it on files that one of them is moving or converting at the same time.
The confirmation prompt accepts "y", "yes", or an empty answer, and any other answer or closed input declines.

The earlier SQLite state in `track-rename/state.db` under the platform data directory is no longer read
and can be deleted.

## User config

trackrename reads the optional `[track_rename]` section of `~/.config/cli-tools.toml`.
It lists track names to skip, with or without the file extension but without a path,
and the defaults of the `--convert`, `--genre`, `--log`, and `--no-state` options.
See [`cli-tools.toml`](../../cli-tools.toml) for the supported options.

## Tests and benchmarks

```shell
cargo test -p cli-tools-track-rename
cargo bench -p cli-tools-track-rename --bench formatting
```

The property tests in [`tests/track_rename_property_tests.rs`](./tests/track_rename_property_tests.rs)
check that formatting never panics and gives trimmed output,
that formatted file names are valid on every platform and parse back to their artist and title,
that written tags read back on every format, and that crate files round trip.
The fuzz targets `track_rename_format` and `track_rename_crate` in [`fuzz/`](../../fuzz) check the same properties further,
and `./mutants.sh --target track-rename` runs mutation testing on the formatting, genre, and crate file code.

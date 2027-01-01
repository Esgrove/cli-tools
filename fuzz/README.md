# cli-tools-fuzz

Coverage guided fuzz targets for the cli-tools libraries,
run with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) on the nightly toolchain.
The crate is its own workspace, so the stable workspace builds never compile it.

| Target             | What it checks                                                                                       |
|--------------------|------------------------------------------------------------------------------------------------------|
| `slb_format`       | Formatting never panics, is idempotent, leaves no fixable violation, and agrees with checking        |
| `dots_format_name` | Name formatting never panics and never produces repeated, leading, or trailing dots                  |
| `common_date`      | Date reordering never panics, and separator collapsing matches a plain loop and is idempotent        |
| `common_simd`      | Every SIMD byte scanning kernel returns what the plain iterator code returns                         |
| `filemove_file_list` | File lists that other programs put on the clipboard are read or refused without panics               |
| `filemove_request` | Queue requests of other processes decode without panics and survive another encoding                  |
| `visaparse_amounts`| Signed currency extraction, integer-cent parsing, and formatting round trips agree and never panic   |
| `filefind_index_parity` | In-memory `redb` database and `MemoryIndex` stay identical across upserts, moves, deletes, and searches |
| `track_rename_format` | Tag, album, genre, and file name formatting never panics, trims, is idempotent, and leaves no forbidden file name characters |
| `track_rename_crate` | Serato crate parsing never panics, and a parsed crate reads back the same after writing |
| `track_rename_id3` | Reading an MP3 or AIFF `ID3v2` tag frame by frame never panics, and a tag that was read is found again after writing it back |

The proptest suites in each crate check the same properties on every `cargo test`.
Fuzzing explores much further from the same starting point.

```shell
rustup toolchain install nightly
cargo install --locked cargo-fuzz

cd fuzz
cargo +nightly fuzz list
cargo +nightly fuzz run --no-include-main-msvc slb_format corpus/slb_format ../crates/slb/tests/fixtures -- -max_total_time=300
cargo +nightly fuzz run --no-include-main-msvc common_simd -- -max_total_time=60
```

`--no-include-main-msvc` only matters on Windows.
Without it cargo-fuzz looks for a `main` function in every DLL of the dependencies, and `titlecase` fails to link.
`build.rs` adds the entry point to the targets instead.
The targets also need the AddressSanitizer library of Visual Studio on `PATH` there, which `./fuzz.sh` finds by itself.

`./test.sh` at the repo root runs every target for 30 seconds after the tests, see `./test.sh -h`.

A crash is saved under `artifacts/<target>/`.
Replay it with `cargo +nightly fuzz run --no-include-main-msvc <target> artifacts/<target>/<file>`,
then turn the input into a unit test in the owning crate and fix it there.
The `corpus`, `artifacts`, and `coverage` directories are not committed.

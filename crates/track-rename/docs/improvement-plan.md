# track-rename improvement plan

Three work items: test coverage, reuse of the shared crates, and formatting performance with single pass stability.
Each numbered task is one or more commits with the `track-rename:` prefix,
or `common:` when the shared crate changes.
Every commit runs `prek` and the scoped checks listed in its task before committing.

## Baseline

Coverage from `cargo llvm-cov nextest -p cli-tools-track-rename`, 90.4 % lines overall:

| File                                | Lines  | Main gaps                                                                      |
|-------------------------------------|--------|--------------------------------------------------------------------------------|
| `bin/trackprint/main.rs`            | 0 %    | No CLI test at all                                                             |
| `bin/crateprint/main.rs`            | 0 %    | No CLI test at all                                                             |
| `bin/trackrename/track_renamer.rs`  | 80 %   | Duplicates crate and genre log (774 to 896), conversion, skip and exclude paths |
| `track.rs`                          | 86 %   | `convert_mp3_to_aif` (301 to 361), unsupported format messages (103 to 119)     |
| `tags.rs`                           | 88 %   | `frame_content` and picture printing (554 to 626), read failure branches        |
| `id3_frames.rs`                     | 85 %   | Malformed frame branches (318 to 335, 433 to 435)                               |
| `utils.rs`, `output.rs`             | 88 to 91 % | Failed file log, divider edge cases                                         |

`formatting.rs`, `genre.rs`, `state.rs`, and `config.rs` are already above 99 %.
Benchmarks already exist in `benches/formatting.rs`, `benches/io.rs`, and `benches/serato.rs`.
Renames already go through `cli_tools_common::safe_rename` and queue `PathChange` records.

Formatting reaches a stable result through `format_until_stable`,
which repeats `format_tags_once` up to 8 times.
One pass runs `REGEX_SUBSTITUTES` three times, `REGEX_COMMON_SUBSTITUTES` and `COMMON_SUBSTITUTES` twice,
and all 44 `REGEX_NAME_SUBSTITUTES` once, each separately for artist and title.
A stable input therefore costs at least two full passes, about 250 regex scans.

## 1. Test coverage

All fixtures are generated in temporary directories or copied from `tests/files/`,
never read from a real DJ library.
Trees use `TempTree`, external tools use `fake_tool`,
and CLI runs set `CLI_TOOLS_CONFIG`, `FILEFIND_DB`, and `FILEFIND_CONFIG`.

### 1.1 Shared test fixture helpers

- Add a `#[cfg(test)]` gated `test_helpers` module in the library
  and a `tests/common/mod.rs` helper for the integration tests,
  with builders for a temporary library: copying a fixture under a new artist and title,
  writing a track with given tags through `tags.rs`, and a zero size or truncated audio file.
- Replace the hand written `fs::remove_file` and `fs::remove_dir` cleanup in
  `track_renamer.rs`, `track.rs`, and `serato_crate.rs` tests with `TempTree` or `tempfile::TempDir` drops,
  so a failing assertion no longer leaves files behind.
- Commit: `track-rename: share temporary library builders between the tests`.
- Check: `cargo nextest run --workspace -E 'package(cli-tools-track-rename)'`.

### 1.2 CLI tests for trackprint and crateprint

- New `tests/trackprint_cli_tests.rs` and `tests/crateprint_cli_tests.rs` with `required-features = ["cli"]`.
- Cover printing every fixture format, a directory with nested subdirectories, a missing path,
  an unsupported file, the Serato output on the `extended_tags` fixtures,
  and `crateprint` on `tests/files/TEST.crate`, on a crate written by `SeratoCrate::write_to_file`,
  and on a truncated crate file.
- Assert on stdout and the exit status through `Command::output()`.
- Commit: `track-rename: test the trackprint and crateprint binaries`.

### 1.3 trackrename integration scenarios

Extend `tests/trackrename_cli_tests.rs` with real file runs in a nested `TempTree`:

- Tags only, rename only, and both, checking the tags read back and the final file names.
- Case only renames, and two tracks that format to the same name in different directories and in the same one.
- Excluded directories, hidden files and directories, and files with unsupported extensions left untouched.
- `--convert` with a fake `ffmpeg` that writes an AIF fixture, checking the MP3 goes to the trash path
  and the index receives the removal. Also the failing `ffmpeg` and missing output branches.
- The duplicates crate and the genre log written into the temporary working directory.
- A second run reporting nothing to do through the state database, and a run after touching a file.
- Non UTF-8 file names on Unix, which must be sanitized and never lose a file.
- Commit per scenario group, for example `track-rename: test conversion of failed MP3 files with a fake ffmpeg`.

### 1.4 Unit tests for the remaining library gaps

- `tags.rs`: `frame_content` for every frame kind, picture summaries, and the read failure branches
  with a truncated file built by the helper from 1.1.
- `id3_frames.rs`: malformed frame headers, sizes past the tag end, and unsynchronised frames,
  built as byte vectors in the test.
- `track.rs`: unsupported and to-be-converted extensions, and `convert_mp3_to_aif` against a fake `ffmpeg`.
- Any bug these tests expose gets its failing test committed together with the fix,
  after confirming the test fails without the fix.
- Commit per module, for example `track-rename: test frame content printing for every ID3 frame kind`.

### 1.5 Property tests

Add to `tests/track_rename_property_tests.rs`:

- File names from `format_filename` pass `cli_tools_common::file_name_problem` and `windows_file_name_problem`.
- `get_tags_from_filename` of a formatted `artist - title` name gives back the formatted artist and title.
- Writing and reading tags through a temporary copy of each fixture format round trips arbitrary text.
- Turn every shrunk failure into an example unit test in the owning module.
- Commit: `track-rename: add property tests for file names and tag round trips`.

Target: every file above 90 % lines, the binaries included.

## 2. Reuse of the shared crates

Each replacement first gets a test that pins the current behavior,
or a test that shows the shortcoming when the shared helper is safer.
Changes to the behavior are listed explicitly.

### 2.1 Path and string helpers

- `utils::get_filename_from_path` duplicates `cli_tools_common::path_to_filename_string`.
  Replace its callers and remove it.
- `utils::normalize_str` duplicates `cli_tools_common::into_nfc` from `paths.rs`. Reuse it.
- `utils::is_not_hidden` duplicates `is_hidden_path`. Reuse it.
- Replace the `to_string_lossy` calls in `track_renamer.rs` (1257 to 1259) and `serato_crate.rs` (273, 308)
  with `os_str_to_string` and `path_to_string`, so invalid bytes are dropped the same way everywhere.
- Evaluate `contains_subpath` against `relative_path_within`.
  They differ, since `contains_subpath` matches anywhere in the path, so keep it unless the callers only need the prefix form.
- Commit: `track-rename: use the common path and normalization helpers`.

### 2.2 Directory walk

- `collect_tracks` walks with `walkdir` and filters only hidden files,
  so it descends into hidden directories like `.Trash` and `._` folders.
  Switch to `cli_tools_common::collect_entries` with `WalkOptions { skip_hidden_and_system: true, .. }`
  and keep the parallel `Track::try_from_path` step.
- Write the test with a hidden directory holding a track first and confirm it fails.
- Commit: `track-rename: skip hidden and system directories when collecting tracks`.

### 2.3 Confirmation prompt

- `utils::confirm` treats every answer except "n" as yes.
  Switch to `cli_tools_common::get_user_confirmation(message, true)`,
  which also accepts Enter as yes but treats unknown input and EOF as no.
  This is safer for a tool that renames files, and is a visible behavior change to note in the commit body and README.
- Commit: `track-rename: use the shared confirmation prompt`.

### 2.4 Atomic writes

- `SeratoCrate::write_to_file` uses `fs::write`, so an interrupted write corrupts the crate Serato reads.
  Use `cli_tools_common::write_atomically`.
- The failed file log and genre log use `File::create` with `writeln!`. Build the text and use `write_atomically`.
- `tags::write_staged` already stages into a sibling temporary file.
  Check whether `copy_file_with_times` or another common staging helper fits,
  and keep the original modification time behavior covered by `tag_write_refreshes_cached_modified_time`.
- Commit: `track-rename: write crates and logs atomically`.

### 2.5 File disposal and index updates

- `convert_mp3_to_aif` checks that the output exists and then trashes the MP3.
  Add the new AIF as a `PathChange` so the index sees it, not only the removal.
- Check `--test` mode removal of the renamed file against `dispose_verified_regular_file`,
  so it can only remove the file it just created.
- Validate the formatted file name with `file_name_problem` before renaming
  and report the problem instead of attempting the rename.
- Commit per change, each with its reproducing test.

### 2.6 Shared crate checks

If any helper moves or changes in `cli-tools-common`,
run `cargo clippy --workspace --all-targets` and `cargo test --workspace`,
since every tool depends on it, and commit those changes separately with the `common:` prefix.

## 3. Benchmarks, optimizations, and single pass formatting

### 3.1 Measure the passes

- Add a `pub(crate)` or test-only counter variant of `format_until_stable` that returns the pass count.
- Add a corpus test over the benchmark corpus and `tests/test_formatting.rs` inputs
  that records which inputs need more than one pass,
  plus a property test asserting `format_tags_once(format_tags_once(x)) == format_tags_once(x)`.
  Mark it ignored at first, since it fails today, and list the failing rules it finds.
- Extend `benches/formatting.rs` with `format_tags_once` alone, with a corpus split into
  already clean names, typical names, and messy names, and with a 10 000 name generated corpus,
  so the cost of the fixed point loop and of unchanged inputs is visible.
- Commit: `track-rename: benchmark formatting passes and measure the inputs needing several`.
- Save a baseline with `cargo bench --bench formatting -- --save-baseline before`.

### 3.2 Make one pass stable

Reorder and merge the rules so the property test from 3.1 passes:

- Run whitespace and bracket normalization once at the start, and once at the end of the pass,
  instead of three bracket passes and two whitespace passes interleaved.
- Make the structural steps, such as `fix_duplicate_parentheses`, `balance_parenthesis`, and `move_feat_from_title_to_artist`,
  idempotent on their own, each with a unit test asserting that applying it twice equals once.
- Move rules whose output can trigger an earlier rule after that rule, or make the earlier rule cover the new form.
- Fix one interacting rule pair per commit, each with the shrunk input as an example test.
- Once the property passes, keep `format_until_stable` only as a `debug_assert` safety check in tests,
  or keep a single verification pass if the cost is low, decided by the benchmark.
- Expected output in `tests/test_formatting.rs` must not change unless a case was unstable before.
  Regenerate only those entries and list them in the commit body.

### 3.3 Faster rule matching

Each change backed by the formatting benchmark against the saved baseline:

- Prefilter `REGEX_NAME_SUBSTITUTES` with one `RegexSet`, and only run the regexes that match.
  Most names match none of the 44 patterns.
- Combine the case insensitive whole word replacements, such as `Dont`, `Cant`, `Dj`, `Sza`, and `Rmx`,
  into one alternation regex with a lookup table for the replacement,
  or an `aho-corasick` automaton with ASCII case insensitivity and word boundary checks.
- Replace the `COMMON_SUBSTITUTES` and `TITLE_SUBSTITUTES` loops with one `aho-corasick` replace pass each.
  Add `aho-corasick` to the workspace dependencies if it wins, since `regex` already pulls it in.
- Format artist and title in one reusable buffer pair instead of allocating new strings per rule and per pass.
- Skip `titlecase` and the uppercase checks with a fast ASCII path.
- Check `format_album` and `genre.rs` with the same approach.
- Commit per optimization, for example `track-rename: prefilter the name rules with a RegexSet`.

### 3.4 Library run

- Profile `trackrename -p` on a generated library of a few thousand copied fixtures with `./profile.sh`,
  and check the `read_and_format` benchmarks in `benches/io.rs`.
- Fix low hanging hot spots found there, such as repeated `path_to_string_relative` calls in `rename_file`,
  repeated metadata reads, or lowercase name allocations in duplicate tracking.
- Commit per change with the benchmark result in the body.

## 4. Guideline pass and final verification

- Run a guideline pass over the changed files per `.agents/commands/guidelines-review.md`,
  including `rsorder` and `slb` on touched sources and Markdown.
- Update `README.md` usage, `crates/track-rename/README.md`, and the benchmark list in `AGENTS.md`
  for new benchmarks and changed behavior.
- Run the full suite from `.agents/commands/all-checks.md`:
  `cargo clippy --fix` for code and tests, `cargo fmt`, `cargo clippy --workspace --all-targets -- -Dwarnings`,
  `cargo test --workspace`, `./mutants.sh --target track-rename`, and the coverage report,
  then fix every finding before finishing.

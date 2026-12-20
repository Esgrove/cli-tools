# track-rename review fix plan

Fixes for every finding of the track-rename review of commit `e017d812`,
ordered so that the test suite is green before behavior changes and data loss is closed first.
Each numbered task is one or more commits with the `track-rename:` prefix,
or `common:` when the shared crate changes.

Rules for every task:

- Write the reproducing test first, run it, and confirm it fails against the current code.
  Then implement the fix and confirm the test passes.
- Run the scoped checks listed in the task, then `prek` on the staged files, before each commit.
- Stage with explicit paths, write a commit body that says what changed and why, and do not amend or push.
- Follow the item order, visibility, naming, and documentation rules of `AGENTS.md`,
  `.agents/rules/code-organization.md`, and `.agents/rules/comments.md` while writing the code.
  Run `rsorder` and `slb` on the touched files.

The default scoped check is:

```shell
cargo nextest run --workspace -E 'package(cli-tools-track-rename)'
cargo clippy --workspace --all-targets -- -Dwarnings
```

## Findings covered

| Finding                                                              | Priority | Task |
|----------------------------------------------------------------------|----------|------|
| Four track-rename tests fail in CI                                   | P2       | 1    |
| CLI tests reach the real Serato directory on Windows                 | P2       | 1.4  |
| Tag frames are lost silently when the ID3 frame walk fails           | P1       | 2    |
| `--print --convert` converts and trashes MP3 files                   | P2       | 3.1  |
| `--print` writes the Serato `Duplicates.crate`                       | P3       | 3.2  |
| One failed rename aborts the run and blocks every later track        | P2       | 4    |
| Formatting rules corrupt real artist and title values                | P2       | 5    |
| Blank artist or title tag, and a title that formats to empty         | P3       | 6    |
| Stale state hides replaced files                                     | P3       | 7.1  |
| A duplicate is reported once and then hidden                         | P3       | 7.2  |
| `State::clean` is never called                                       | P3       | 7.3  |
| Word rules hit real words, and feat lists are doubled                | P3       | 8    |
| `--all-tags` without `--force` prompts without naming the file       | P3       | 9    |
| Lower-severity formatting items that the review did not rerun        | P3       | 10   |
| Serato crate path format on Windows is unverified                    | open     | 11   |

## 1. Make the track-rename tests pass on every platform

These are test defects, so the tests themselves are the reproduction.
Confirm each one fails for the stated reason before changing it:
locally where that is possible, and from the log of CI run 50619306035 otherwise.

### 1.1 Zero size file test depends on a host ffmpeg

- `test_zero_size_file_skips_processing` in `src/bin/trackrename/track_renamer.rs` sets `convert_failed`,
  so `run()` fails where ffmpeg is not installed.
- Reproduce locally by running the test with a `PATH` that has no ffmpeg.
- Call `gather_files`, `process_tracks`, and `update_state` directly instead of `run()`,
  which keeps the assertion that a zero size MP3 is not converted.
- Commit: `track-rename: run the zero size file test without ffmpeg`.

### 1.2 Conversion test fake ffmpeg cannot find `cp`

- `successful_conversion_replaces_the_mp3_with_the_aif_file` in `tests/trackrename_cli_tests.rs`
  replaces `PATH` with the fake tool directory, so the script's `cp` exits with status 127.
- The test is Linux only. Confirm the cause from the CI stderr after adding the stderr text to the assertion message.
- Append the inherited `PATH` after the tool directory for this test,
  so the fake `ffmpeg` still wins the lookup.
- If the test then fails at `trash::delete` on the headless runner, set `XDG_DATA_HOME` inside the temporary home.
- Commit: `track-rename: let the fake ffmpeg of the conversion test find cp`.

### 1.3 Windows path expectation

- `test_track_with_special_characters` in `src/track.rs` expects a backslash before the file name on Windows,
  but `Track::composed_path` keeps the path as given.
- Assert `track.path` against `dunce::simplified(path)` on every platform and drop the Windows branch.
- Commit: `track-rename: expect the given path form in the special characters test`.

### 1.4 Serato Subcrates directory override

- `dirs::home_dir()` ignores `HOME` on Windows,
  so `duplicates_in_different_directories_are_listed_and_written_to_a_serato_crate` fails there.
  On a Windows machine with Serato,
  every CLI test with duplicates also writes temporary paths into the real `Duplicates.crate`.
- Read a `CLI_TOOLS_SERATO_SUBCRATES` environment variable in `serato_crate::default_subcrates_directory`,
  falling back to `~/Music/_Serato_/Subcrates`.
  An empty value means no directory, so a run writes no crate.
- Set the variable in `trackrename_command`, and in the `crateprint` CLI test command,
  to a directory inside the temporary home. Tests that do not create it get no crate.
- Add unit tests for the override, the empty value, and the default.
- Document the variable in `crates/track-rename/README.md` next to `CLI_TOOLS_DB`,
  and add the rule to the testing section of `AGENTS.md`.
- Commit: `track-rename: override the Serato Subcrates directory from the environment`.

Check for task 1:
the default scoped check, then push nothing and confirm with the user
that the next CI run is green for `cli-tools-track-rename` on all three platforms.

## 2. Keep every frame when the ID3 frame walk fails

### 2.1 Reproducing tests

- Add a fixture builder to the `id3_frames` tests that writes an `ID3v2.4` tag whose frames have plain big-endian sizes,
  with one frame of 200 bytes and four frames after it.
- Tests that must fail first:
    - `read_id3v2_from_bytes` returns every frame of that tag with its full content.
    - A second tag where the plain size has no high bit set, 256 bytes, so the syncsafe reading misaligns
      instead of being rejected.
    - A CLI test in `tests/trackrename_cli_tests.rs`:
      `--force --all-tags` on the first file keeps the album, genre, key, and BPM frames.
    - A CLI test with a tag that no reading can walk, a frame size past the end of the tag:
      the file is byte for byte unchanged after `--force --all-tags`, and the output names the file.
- Commit: none yet, the tests land with their fixes below.

### 2.2 Walk `ID3v2.4` tags with plain frame sizes

- In `walk_tag`, when the syncsafe walk of an `ID3v2.4` tag fails or yields a frame id
  that is not four characters of "A" to "Z" and "0" to "9", walk the body again with plain big-endian sizes.
- Use the plain walk only when it reaches the padding or the end of the tag and every frame id is valid.
  Otherwise keep the result or the error of the syncsafe walk.
- Record on `RawTag` that the sizes are plain,
  and have `decode_isolated_frame` rewrite the size field of the isolated copy as syncsafe,
  since lofty reads `ID3v2.4` sizes that way.
- Update the module documentation, `docs/tags.md`, and `docs/lofty-bugs.md` with the case.
- Extend the `track_rename_id3` fuzz target with a tag of plain sizes in its seed corpus,
  and run it for 5 minutes: `cd fuzz && cargo +nightly fuzz run track_rename_id3 -- -max_total_time=300`.
- AudioBatch reads tags the same way.
  Note the case in the commit body so the matching change can be made there, outside this plan.
- Commit: `track-rename: read ID3v2.4 tags written with plain frame sizes`.

### 2.3 Never write a tag that was read through the fallback

- Add a `walk_error: Option<String>` field to `ReadTags`, set in the `Err(walk_error)` branch of `read_id3_tags`.
- `FileTags::read_quiet` returns `None` for such a read, so the sequential loop reports it.
- `FileTags::read_reporting` prints the walk error with the file name as a warning.
- `TrackRenamer::process_track` skips the tag write and the rename of such a track, marks it `not_processed`,
  counts it in a new `unreadable_tags` statistic, and adds it to the failed files log when `--log` is set.
  `trackprint` still prints the frames that were recovered, with the warning.
- Commit: `track-rename: leave files alone when their ID3 tag cannot be walked`.

Check for task 2: the default scoped check,
`cargo bench --bench io -- --quick` to confirm tag reading has not slowed down,
and `./mutants.sh --diff`.

## 3. Make `--print` change nothing but logs

The genre log and the failed files log are still written in print mode,
which `genre_statistics_are_printed_and_logged_to_the_working_directory` already asserts.

### 3.1 Conversion in print mode and without confirmation

- Failing CLI tests first, with a fake `ffmpeg` that records its invocation in a marker file:
    - `--print --convert` on an unreadable MP3 leaves no marker and prints that the file would be converted.
    - `--convert` with closed input and without `--force` leaves no marker.
- In `read_tags_or_convert`, skip the conversion when `print_only` is set,
  and ask through `confirm()` unless `force` is set.
- Commit: `track-rename: do not convert files in print mode or without confirmation`.

### 3.2 Serato crate in print mode

- Failing CLI test first: `--print` on two duplicates with an existing Subcrates directory writes no `Duplicates.crate`.
- In `write_duplicates_crate`, return early for `print_only` after printing how many tracks the crate would get.
- Commit: `track-rename: do not write the duplicates crate in print mode`.

Check for task 3: the default scoped check, and update the `--print` wording in `crates/track-rename/README.md`.

## 4. Continue the run after a failed rename

### 4.1 Refuse over-long file names

- `cli_tools_common::file_name_problem` gets a check for names longer than 255 bytes of UTF-8,
  the limit shared by APFS, ext4, and within the NTFS limit of 255 UTF-16 units.
- Unit tests first in `crates/common/src/utils.rs` for 255 and 256 bytes and for a multi-byte name.
- `dirmove` and `dupefind` also call it, so run their tests:
  `cargo nextest run --workspace -E 'package(cli-tools-common) | package(cli-tools-dirmove) | package(cli-tools-dupefind)'`.
- Commit: `common: refuse file names longer than 255 bytes`.

### 4.2 Report a rename failure and go on

- Failing tests first:
    - A CLI test with two tracks where the first formats to a name of 300 characters:
      the second track is still processed and renamed, and the exit status is success.
    - A unit test in `track_renamer.rs`, Unix only, with a read-only directory:
      the rename error is counted, the track is `not_processed`, and the next track is processed.
- In `rename_file`, handle the errors of `safe_rename` and `renamed_track` per track:
  print the error, set `not_processed`, and count it in a new `rename_failed` statistic shown in the summary.
- In `run`, call `update_state` before returning a processing error,
  so the tracks finished before a fatal error are not processed again.
- Commit: `track-rename: keep processing after a file cannot be renamed`.

Check for task 4: the default scoped check and `./mutants.sh --diff`.

## 5. Formatting rules that corrupt real names

All in `src/formatting.rs`, with the examples added to the tables in `tests/test_formatting.rs` first.
Every commit runs the property tests and the formatting benchmark:

```shell
cargo nextest run --workspace -E 'package(cli-tools-track-rename)'
PROPTEST_CASES=20000 cargo test -p cli-tools-track-rename property
cargo bench --bench formatting -- --quick
```

Save a baseline before the first change with `cargo bench --bench formatting -- --save-baseline before`
and compare the last commit against it. A rule fix must not cost a measurable slowdown.

| Step | Input artist and title                                   | Current result                  | Expected result                              |
|------|----------------------------------------------------------|---------------------------------|----------------------------------------------|
| 5.1  | `Daft Punk & Pharrell Williams`, `Get Lucky feat. Pharrell` | `Daft Punk Williams feat. Pharrell` | `Daft Punk & Pharrell Williams feat. Pharrell` |
| 5.1  | `Earth, Wind & Fire`, `Song feat. A, B, & C`             | `EarthWindFire feat. A, B, & C` | `Earth, Wind & Fire feat. A, B & C`          |
| 5.2  | `Artist`, `Song (Radio Edit) - (Clean)`                  | `Song (Radio EditClean)`        | `Song (Radio Edit) (Clean)`                  |
| 5.3  | `Artist`, `Hot 97 FM` and `Top 100 DJs`                  | `Hot` and `Top`                 | unchanged                                    |
| 5.4  | `Justin Timberlake & *NSYNC`, `Song`                     | `Justin Timberlake &NSYNC`      | `Justin Timberlake & NSYNC`                  |

- 5.1 `move_feat_from_title_to_artist`: split the artist on its delimiters
  and remove only the items that equal a featured artist. Drop empty items of the feat list.
  Keep the existing `FEAT_TEST_DATA` cases passing.
  Commit: `track-rename: remove featured artists only as whole names`.
- 5.2 `COMMON_SUBSTITUTES`: replace `") - ("` with `") ("`.
  Commit: `track-rename: keep both groups when a dash separates parentheses`.
- 5.3 `RE_BPM_WITH_TEXT_PARENTHESES` and `RE_BPM_WITH_EXTRA_TEXT`: require a key after the number,
  a Camelot key such as "8A" or a note such as "F#m", or the text "bpm".
  Keep the `650 CC` and `Poison (95 EQ)` cases passing and add `Section 80 EP`, `Route 66 VIP`, and `Song (99 VIP)`.
  Commit: `track-rename: remove a trailing BPM only when a key or bpm follows it`.
- 5.4 The asterisk rule keeps the whitespace before the removed asterisks.
  Commit: `track-rename: keep the space before removed asterisks`.

The state stores the crate version, so already processed files get the corrected rules
after the next version bump, or with `--no-state`. Bumping the version is left to the user.

## 6. Blank and emptied artist and title

- Failing tests first:
    - Unit tests for `TrackTags::parse_tag_data` with a blank artist tag and with a blank title tag:
      the value comes from the file name, as it does for a missing tag.
    - A CLI test: `Real Artist - Song Title.mp3` with an artist tag of one space keeps its name.
    - Formatting tests: the title `(Original Mix)` and the title `...` with artist `Artist` keep a non-empty title.
- `parse_tag_data` treats a tag that is empty after trimming as missing.
- `format_tags_for_artist_and_title` keeps the trimmed input value
  when the rules reduce a non-empty artist or title to nothing.
- Commits: `track-rename: treat blank artist and title tags as missing`
  and `track-rename: keep a title that the rules would empty`.

Check: the default scoped check and the property tests.

## 7. State and duplicates

### 7.1 Detect replaced files

- Failing unit test first in `track_renamer.rs`:
  a stored state with a newer modified time than the file gives `check_state` true.
- Compare with `!=` in `check_state`.
- Commit: `track-rename: process a file again when its modified time differs in either direction`.

### 7.2 Keep reporting an unresolved duplicate

- Failing CLI test first: three runs with `--force` on two copies of one track in one directory.
  The third run still prints "Duplicate:" for the copy that kept its name.
- Set `not_processed` in the first duplicate branch of `rename_file`, as the `SkippedExisting` branch does.
- Commit: `track-rename: report a duplicate on every run until it is resolved`.

### 7.3 Stale state entries

- Failing unit test first: after a rename and after a conversion, the state has no entry for the old path.
- Record the old path of each renamed or converted track
  and remove those keys in the write transaction of `State::batch_insert`,
  through a new `State::update` that takes both lists.
- `State::clean` stays unused by the binaries. Decision for the user:
    - Default: remove `State::clean` and its tests, since the targeted removal covers the stale paths the tool creates.
    - Alternative: keep it and add a `-C, --clean-state` option to `trackrename`,
      with the README usage and a CLI test.
      It also removes entries of files on drives that are not connected.
- Commit: `track-rename: remove the state of the old path after a rename or conversion`.

Check for task 7: the default scoped check.

## 8. Word rules and doubled feat sections

Examples go into `tests/test_formatting.rs` first. Checks as in task 5.

| Input                                     | Current result               | Expected result              |
|-------------------------------------------|------------------------------|------------------------------|
| artist `Little Feat`                      | `Little feat.`               | unchanged                    |
| title `7 In The Morning`, `12 In A Row`   | `7'' The Morning`, `12'' A Row` | unchanged                 |
| title `Song w/o Drums`                    | artist gets `feat. o Drums`  | unchanged                    |
| title `Song (DJCity.com)`                 | `Song (.com)`                | `Song`                       |
| `Artist feat. A`, `Song feat. A & B`      | `Artist feat. A feat. A & B` | `Artist feat. A & B`         |

- Leave a bare "feat" or "ft" alone when it is the last word of the artist.
- Convert "7 in" and "12 in" to inches only at the end of the text or before a closing parenthesis,
  a dash, or a word such as "Mix", "Edit", "Version", or "Vinyl".
- Exclude "w/o" from the "w/" rule.
- Remove the whole `djcity.com` address with its surrounding brackets.
- Merge the feat list of the title into an existing feat section of the artist, without repeating names.
- The `Im` to `I'm` rule also changes German and Korean text such as `Tief Im Westen`,
  and `Im In Love` is an asserted case. Decision for the user:
    - Default: keep the rule and record `Tief Im Westen` in the tests as known behavior.
    - Alternative: apply it only when the next word is one of a short list of English words.
- One commit per rule, for example `track-rename: keep a band name that ends in Feat`.

## 9. Name the file before the `--all-tags` prompt

- Failing CLI test first: `--all-tags` with the answer "n"
  on an already formatted file prints the file name before "Proceed?".
- In `fix_tags`, show the track and a "Write tags:" header when `write_all_tags` writes an unchanged tag,
  and print the divider after it.
- Commit: `track-rename: show the track before asking to rewrite its tags`.

## 10. Lower-severity formatting items the review did not rerun

Reproduce each with a test first. Drop an item that does not reproduce and say so in the task notes.

- The parenthesis collapse regexes in `formatting.rs` and `genre.rs`:
  genre `Funk ())` gives `Funk (`, and `Album (Deluxe))` keeps both parentheses.
- The `dirty!` rule never matches `Song (Dirty!)`, since a word boundary cannot follow "!".
- All-caps input: `DAFT PUNK FEAT. PHARRELL` stays upper case next to a title-cased title,
  and the title `DJ DJ DJ DJ` becomes `Dj Dj Dj Dj`.
- Duplicate genres: `Pop / Pop` gives `Pop, Pop`.
- `Song (Live), Pt. 2` gives `Song (Live), (Pt. 2)`.
- `get_tags_from_filename("Various Artists - Song")` returns `None` instead of an empty artist and the title `Song`.
- Commits per fix with the `track-rename:` prefix. Checks as in task 5.

## 11. Serato crate paths on Windows

- `path_to_crate_string` strips the leading "/" on macOS and keeps the drive letter on Windows.
- This needs a crate file that Serato wrote on Windows.
  Ask the user for one, print its `ptrk` values with `crateprint -t`,
  and compare them with the paths `SeratoCrate::to_bytes` writes for the same tracks.
- If they differ, add the Serato-written crate as a test fixture, match the format in `path_to_crate_string`
  and `parse_track_entry`, and commit as `track-rename: write Windows crate paths the way Serato does`.
- If they match, record the result in `docs/` and close the item.

## 12. Guideline pass and final verification

- Run a guideline pass over the changed files per `.agents/commands/guidelines-review.md`,
  with `cargo run --bin rsorder -- crates/track-rename crates/common` and `slb` on the touched sources and Markdown.
- Update `crates/track-rename/README.md` and `crates/track-rename/docs/tags.md` for the changed behavior,
  and the root `README.md` usage output if task 7.3 adds an option.
- Run the full suite from `.agents/commands/all-checks.md`:

```shell
cargo clippy --fix --allow-dirty --workspace
cargo clippy --fix --allow-dirty --workspace --tests
cargo fmt
cargo clippy --workspace --all-targets -- -Dwarnings
cargo build --workspace
cargo test --workspace
PROPTEST_CASES=20000 cargo test --workspace property
./mutants.sh --target track-rename
./mutants.sh --target common
prek run --all-files
```

- Fix every finding, warning, formatting issue, and test failure the full run reports.
- Remove this plan file in a final `track-rename:` commit once every task is done.

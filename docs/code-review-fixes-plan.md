# Code review fixes plan

A plan for fixing the findings of the whole workspace code review made on 2026-12-26 at commit `569d0bb9`,
checked again the same day on the `filemove` branch at commit `c0bb5477`.
The review covered every crate under `crates/`, the `fuzz/` workspace, the root scripts, and the manifests.
It found no release blocking defect, twelve normal defects, and a set of low impact ones.
The second check dropped none of them, added tasks 0.1, 0.2, and 1.7, and extended tasks 4.2, 7.3, and 7.4 to filemove.

## Goal

- Every confirmed finding is fixed with a regression test that failed before the fix.
- Every unconfirmed finding is either reproduced and fixed, or dropped with the reason written down.
- No fix changes behavior outside its finding, and the shared crates stay green for every dependent crate.

## How to read the tasks

- File and line references are from commit `c0bb5477`. Find the function by name when the lines have moved.
- Each numbered task is one commit unless it says otherwise.
  The text in backticks after a task number is its commit summary,
  and every commit gets a short body saying what was wrong and what changed.
- Task numbers name the area, not the order. The order is in [Order of work](#order-of-work).
- "Reproduced" means the defect was seen by running a binary or a test on scratch files.
  "Traced" means the code was read from the trigger to the failure, and nothing was run.
  "Unconfirmed" means the code path exists and the trigger was not shown.

## Relation to the filemove plan

[filemove-plan.md](filemove-plan.md) is implemented on the `filemove` branch from another machine.
Phases 1 to 5 are done at `c0bb5477`, and task 6.1 followed in `60760321`.
The rest of phase 6, the GUI, phase 7, the Explorer integration, phase 8, one engine for the existing movers,
and phase 9, the verification, remain.

### What filemove changed for this plan

| Change on the branch | Tasks it affects |
| --- | --- |
| `PathChange::Created` adds copied files to the index | 5.1, 5.3, 5.6 |
| `drive.rs` and `physical_drive.rs` hold more drive helpers | 1.3 |
| `StagedCopy` and `create_unique_sibling_file` exist in `common` | 6.3 |
| The filemove queue, its journal, and its locks use `cli-tools.redb` from several processes | 7.2, 7.3 |
| filemove numbers existing names with the same extension split | 4.2 |
| filemove has a config section with a nested table | 7.4 |
| Lint findings and a failing test off Windows | 0.1, 0.2 |

The sources of xtask, slb, track-rename, qtorrent, dots, vconvert, thumbs, visaparse, vres, rsorder, rsbump,
dupefind, and db are the same as at the review.

### Branch and ownership

- The fixes go on their own branch, `code-review-fixes`, cut from `origin/filemove`.
  Fetch and merge `origin/filemove` before each phase, and never rebase or push it without being asked.
- The commits inside `crates/filemove`, and tasks 0.1 and 0.2, belong to the machine that works on filemove.
  They are marked "filemove branch" below.
  Doing them on both sides would only produce conflicts.
- The remaining filemove phases also edit the root `Cargo.toml` and `Cargo.lock`, `AGENTS.md`, `README.md`,
  `cli-tools.toml`, `xtask.toml`, the install scripts, and `fuzz/`.
  Keep edits to these files small and in the commit of their task.
- `docs/filemove-plan.md` is not edited from here.

### Order of work

| Step | Tasks | Must land before | Why |
| --- | --- | --- | --- |
| 1 | 0.1, 0.2 | Every other task | Clippy and the tests fail off Windows, so no other task can pass its checks there |
| 2 | 3.1, then 6.1 | Any full test run on a Mac | The tests write to the real Serato library and the real Trash |
| 3 | 7.2, 7.3, 4.2, 7.4 | filemove 6.3, and 6.11 for 7.4 | The GUI and the terminal share the database and the locks, and the GUI edits the drive types |
| 4 | 1.3, 1.5, 1.7, 5.1, 5.3, 5.6 | filemove phase 7 | Explorer copies and moves then reach the index through these paths, and 1.7 needs 1.3 and 1.5 |
| 5 | 1.1, 1.2, 1.4, 1.6 | Nothing in filemove | The other data loss defects, which are the most important of the independent tasks |
| 6 | 7.1 | filemove phase 8 | Phase 8 replaces this mover and has to port the new test |
| 7 | All other tasks | Phase 8 of this plan | Independent of filemove |

Step 5 does not wait for steps 3 and 4 when filemove is not ready for them.
A task whose filemove phase has started first still lands, with the merge handled on this branch.

### Platforms

- macOS verifies tasks 3.1, 6.3, 6.4, 7.2, and the `/Volumes` half of 1.4.
- Windows or its CI job verifies the drive letter half of 1.4, the NTFS branches of 5.1 and 5.7,
  and the real behavior behind 1.7 and 5.6.
- CI builds, lints, and tests on Linux, macOS, and Windows for every pull request.
  Report a task as not verified on a platform until a run there has passed.

### Test baseline at the second check

On macOS, 1956 of 1957 tests passed in `filemove`, `filefind-common`, `filefind-daemon`, `db`, and `common`,
in a run started at `822c30c5` without the two Trash tests of task 6.1. The one failure is task 0.2.
The 149 `filemove` tests were run again at `c0bb5477` with the same single failure.
The other crates were not run, and nothing was run on Windows.

## Rules for every task

- Write the reproducing test first and run it against the unchanged code.
  It must fail for the reason the task describes. Then make the fix and run it again.
  A test that cannot be made to fail means the finding is wrong, so stop and record that instead of fixing.
- Expected values are the correct result, never the current output.
  Do not widen an assertion or change an unrelated expectation to get a pass.
- Tests are root level `#[cfg(test)] mod test_*` modules with no nesting, build trees with `TempTree`,
  and never write to the terminal.
  CLI tests set `CLI_TOOLS_CONFIG`, `CLI_TOOLS_DB`, `FILEFIND_DB`, and `FILEFIND_CONFIG` for every binary run,
  and filemove tests that reach the queue also set `FILEMOVE_IPC_PATH`.
- Until task 3.1 has landed, set `CLI_TOOLS_SERATO_SUBCRATES` to an empty string for every test run on a Mac.
  Until task 6.1 has landed, leave out the tests that match `deletes_local`.
- Before each commit, run on the touched package:
  `cargo fmt`, `cargo clippy -p <package> --all-targets -- -Dwarnings`,
  `cargo nextest run --workspace -E 'package(<package>)'`,
  `cargo run --bin rsorder -- <touched files>`, `slb` on the touched sources and Markdown, and the `prek` hooks.
- A task that touches `common`, `db`, `media`, or `filefind-common` also runs the workspace checks,
  `cargo clippy --workspace --all-targets -- -Dwarnings` and `cargo nextest run --workspace`.
- Stage explicit paths. Do not amend or push. Commit messages follow `.agents/rules/commit-messages.md`.
- New and changed code follows `AGENTS.md`, `.agents/rules/code-organization.md`, and `.agents/rules/comments.md`:
  `//!` documentation on every new file, docstrings on structs and functions, the item order, no `unwrap`,
  narrow visibility, and comments that describe the current behavior instead of the change.
- A fix on a hot path runs the benchmark of that path before and after.
  A slowdown needs a reason in the commit body.
- `clippy --fix` removes imports that only the branches of another platform use.
  Review its diff in every file with `cfg(unix)` code on Windows, and with `cfg(windows)` code on macOS.
- When a task changes CLI help text or a config option,
  update the usage output in `README.md` and the example in `cli-tools.toml` or `filefind.toml` in the same commit.
- When a task changes a behavior that an `AGENTS.md` or a crate `README.md` describes, update that text in the same commit.

## Phases

| Phase | Area | Tasks |
| --- | --- | --- |
| 0 | Checks that fail off Windows | 0.1 to 0.2 |
| 1 | Data loss | 1.1 to 1.7 |
| 2 | slb changing code and missing prose | 2.1 to 2.7 |
| 3 | track-rename and qtorrent | 3.1 to 3.6 |
| 4 | dots | 4.1 to 4.2 |
| 5 | filefind | 5.1 to 5.7 |
| 6 | Other tools and shared crates | 6.1 to 6.9 |
| 7 | Unconfirmed findings | 7.1 to 7.6 |
| 8 | Full verification | 8.1 to 8.3 |

The phases group the tasks by area. [Order of work](#order-of-work) says when each one is done.

### Phase 0: checks that fail off Windows

0.1 `common: fix the lints that only show off Windows` (filemove branch)

- **Defect, reproduced on macOS:** `cargo clippy --workspace --all-targets -- -Dwarnings` stops in `common`.
  `PhysicalDrive::from_share` at `crates/common/src/physical_drive.rs:45` is used only by Windows code and by tests,
  and `exchange` at `crates/common/src/ipc/client.rs:110` takes its `IpcStream` by value without consuming it.
  The `prek` clippy hook fails for the same reason, and the CI jobs for macOS and Linux would too.
- **Fix:** gate `from_share` with `cfg(any(windows, test))`, as `drive_letter_name` in the same file is.
  Give the Unix `exchange` a signature that passes without changing the Windows one,
  or expect the lint there with a reason.
- **Test:** none, since behavior does not change. Clippy passes on macOS, and still passes on Windows.
- **Note:** these are the only two findings when the lints are capped to warnings for the whole workspace.

0.2 `filemove: set the drive type in the queue tests` (filemove branch)

- **Defect, reproduced on macOS in every run:**
  `jobs_run_after_each_other_and_report_what_they_did` in `crates/filemove/src/queue.rs`
  waits 20 seconds for `WaitReason::JobLimit` and fails.
  The drive type cannot be detected off Windows, so the temporary directory counts as `hdd`,
  which allows one job, and the second job waits with `WaitReason::Job` instead.
  The same happens on a Windows machine whose temporary directory is on a hard disk or a SATA drive.
- **Fix:** the `Setup` of these tests sets the drive type to `nvme` in its config,
  so only the global limit holds the second job.
- **Test:** the test itself, on macOS and on Windows.

### Phase 1: data loss

1.1 `xtask: clean a CMakeCache directory only when it is a build directory`

- **Defect, reproduced:** `crates/xtask/src/clean/detectors.rs:275-287` classes any directory with a `CMakeCache.txt`
  and no `CMakeLists.txt` or `.git` entry as a CMake build, and `cmake_target` at `:607-627` removes all of it.
  A source directory where `cmake native` was run by mistake is deleted with its sources.
- **Test first:** a `TempTree` with `.git/`, `sub/CMakeCache.txt`, `sub/src/main.cpp`, and `sub/native/CMakeLists.txt`.
  The detector must report no target for `sub`. Add the same tree to the `xtask clean` CLI tests with `-f`,
  and assert `sub/src/main.cpp` still exists.
- **Fix:** read `CMAKE_HOME_DIRECTORY` from the cache.
  The directory is a build directory only when it holds a `CMakeFiles` directory
  and the recorded source directory is outside it.
  A cache that cannot be read, has no such key, or names a source directory at
  or below the cache directory is skipped as an in-source build, the same way the `CMakeLists.txt` case is.
- **Also:** keep a test for a real out-of-source build, so the detector still finds it.
  Run `cargo bench --bench clean -- --quick`, since the detector runs once per scanned directory.

1.2 `xtask: check a configured target directory for Cargo output before cleaning it`

- **Defect, traced:** `detect_cargo_config_target_dir` at `detectors.rs:513-542`
  and the `CARGO_TARGET_DIR` branch at `:487-511` trust the configured path after only an `is_real_directory` check.
  A `build.target-dir` pointing at a shared or mistyped directory is listed for deletion.
- **Test first:** a repository whose `.cargo/config.toml` sets `build.target-dir = "../shared"`,
  where `shared` holds ordinary files. The detector must report no target.
- **Fix:** list the directory only when it holds `CACHEDIR.TAG` or `.rustc_info.json`,
  which Cargo writes to every target directory.

1.3 `common: move the offline mount checks out of media`

- **Why:** tasks 1.4, 1.5, and 1.7 need `is_definitively_missing` and `mount_root_is_available`,
  which live in `crates/media/src/scan_cache/reconcile.rs:269-330` behind the `scan-cache` feature.
  visaparse and the filefind daemon do not depend on `cli-tools-media`.
- **Change:**
  move `is_definitively_missing`, `mount_root_is_available`, and `volume_mount_root` to `crates/common/src/drive.rs`
  and re-export them from `cli_tools_media::scan_cache`, so vconvert keeps compiling unchanged.
- **Keep apart:** `nearest_existing_directory` in `drive.rs`
  and the share parsing in `physical_drive.rs` answer other questions,
  so do not merge the functions with them.
- **Tests:** move every test of the three functions with them, including the cases at `scan_cache.rs:965-1012`.
  No case is dropped.
- **Checks:** the whole workspace, since `common` changed.

1.4 `visaparse: keep the statements of an offline drive when pruning`

- **Defect, traced:** `probe_source_presence` maps `ErrorKind::NotFound` to `ConfirmedMissing`,
  at `crates/visaparse/src/database/sync.rs:145-152`.
  The standard library reports a missing drive letter and an unreachable share as `NotFound` on Windows,
  so `visaparse status -P` deletes the stored statements of a drive that is only disconnected.
- **Test first:** a unit test that probes a path on a drive letter with no volume on Windows,
  and a path below a missing `/Volumes/<name>` on macOS, and expects `Inaccessible`.
  Add a database test that runs the prune with the real probe on such a path and expects the statement to stay.
- **Fix:** return `ConfirmedMissing` for `NotFound` only when `mount_root_is_available` holds for the path.
- **Also:** correct the doc comment so it states the rule the code follows.

1.5 `filefind-daemon: stop pruning a volume that goes offline during the pass`

- **Defect, unconfirmed timing, clear code path:**
  `filter_online_volume_entries` at `crates/filefind-daemon/src/pruner.rs:312-356` checks each volume root once,
  before the per entry loop at `:385-499`.
  A share that drops during the loop answers `NotFound` for every later probe at `:303-309`,
  and those entries are deleted.
- **Test first:** `prune_missing_entries_with_probe` with a probe that answers `Present` for the volume root on its first call
  and `Missing` for every path after it, the root included. No entry may be deleted.
- **Fix:** before deleting, probe the mount root of every volume that has missing entries once more,
  and drop the deletions of a volume whose root is no longer `Present`.
- **Also:** use the helper of task 1.3 in `probe_path_presence`, so one definition of "missing" serves both tools.

1.6 `track-rename: keep files with unreadable tags out of the state`

- **Defect, reproduced:** `process_track` at `crates/track-rename/src/bin/trackrename/track_renamer.rs:324-330` returns
  after a failed tag read without setting `track.not_processed`, and `update_state` at `:792-798` stores the file.
  The next run prints "All Good" and skips it, also after a `--print` preview.
  The empty formatted name branch at `:354-358` has the same gap.
- **Test first:** extend `unreadable_files_are_logged_to_the_working_directory` in `tests/trackrename_cli_tests.rs`,
  or add a test beside it, that runs the same command twice without `--force` on the second run
  and expects "Failed:      1" both times.
- **Fix:** set `not_processed` in both branches, as the walk error, zero size, and duplicate branches do.
- **Note:** files stored by earlier runs stay skipped until they change. One run with `--no-state` reads them again.
  Do not bump the state version for this, since that would reprocess every library once.

1.7 `filefind-daemon: keep the index of a watched root that disappears`

- **Defect, traced in notify 9.0.1 and the daemon, found in the second check:**
  when a directory read fails with "access denied" and the watched directory is missing or being deleted,
  notify on Windows sends a remove event for the watched root itself, not an error, and stops watching it.
  `handle_deleted_event` at `crates/filefind-daemon/src/daemon.rs:1699` then deletes the entry and everything below it.
  The walk stores the root as its first entry, so a share that drops this way can lose its whole index.
- **Confirm first, on Windows:** disconnect a share while it is watched and record what notify reports.
  When a dropped share always reports an error instead, this only concerns a root that was really deleted.
  The fix is still correct then, and the commit body says what was seen.
- **Test first:** pass a delete event for a configured root with indexed children, while the root cannot be reached.
  Every entry must stay and a rescan must be requested.
  A delete event for a directory below the root still removes its subtree.
- **Fix:** a remove event for a watched root never deletes entries.
  It marks the watch as dead for task 5.6 and requests a rescan,
  and the pruner with the rule of task 1.5 decides what is missing.

### Phase 2: slb changing code and missing prose

Every task in this phase adds its input as a unit test in the scanner or comment tests
and as a case in the formatter tests that checks the text is unchanged by fix mode.
Run `cargo bench --bench semantic_line_breaks -- --quick` before and after tasks 2.1, 2.2, and 2.6,
since they touch the scanner and tokenizer loops,
and run the `slb_format` fuzz target for five minutes after the phase.

2.1 `slb: open a YAML quoted scalar only where a scalar can start`

- **Defect, reproduced:** every `'` in YAML code reaches `scan_quote` at `crates/slb/src/scanner.rs:477-479`,
  and an unterminated quote becomes a multi-line string at `scanner/literals.rs:232-240`.
  The apostrophe in `title: Don't panic` flips the string state,
  so `#` lines inside a later block scalar are joined and real comments in between are not checked.
- **Test first:** the file below must report nothing and stay unchanged.

  ```yaml
  title: Don't panic
  body: |
    It's a summary
    # Changes in the build that the
    # pipeline produced today
  ```

  A second file must report the wrapped comment after `name: Don't skip`.
- **Fix:** in YAML, a quote starts a string only at the start of a scalar:
  at the start of the line content, or after ":" or "-" followed by a space,
  after "[", "{", or ",", or after a tag or an anchor.
  A quote anywhere else is plain text.
- **Also:** keep `key: 'it''s # not' # c` from `comments.rs:1368` passing.

2.2 `slb: skip backslash escaped characters outside shell strings`

- **Defect, reproduced:** `scan_normal` at `scanner.rs:442-533` has no backslash case for shell and Dockerfile syntax.
  `echo it\'s ready` and the `'it'\''s'` idiom leave one quote open,
  so the lines of a following multi-line quoted string are read as comments and joined.
- **Test first:** both forms followed by a multi-line single quoted string that holds `#` lines.
  Nothing may be reported.
  Add `\"` and `\#` cases.
- **Fix:** for syntaxes with shell escaping, a backslash outside a string consumes the next character.
  Add the backslash to the `normal_set` of those kinds in `string_syntax.rs:154-194`.

2.3 `slb: do not read a shift inside shell arithmetic as a heredoc`

- **Defect, reproduced:** `RE_HEREDOC` at `crates/slb/src/literal_syntax.rs:10-13` matches `<< 4)` in `size=$((1 << 4))`.
  Every later line is then inside a heredoc with the delimiter "4", and the file reports no violations.
- **Test first:** the shift line followed by a wrapped comment must report the comment.
- **Fix:** ignore `<<` while the scanner is inside `((`, with or without a leading `$`.

2.4 `slb: skip the first line as a shebang only when it is one`

- **Defect, reproduced:** `comments.rs:147-151` skips any first line that starts with `#!`,
  so the Rust inner attribute `#![doc = r#"` never opens its raw string and the string body is reflowed.
- **Test first:** the four line Rust file with a raw string doc attribute must stay unchanged.
- **Fix:** a first line starting with `#![` in Rust is scanned as code. Every other `#!` first line is still skipped.

2.5 `slb: give Dart its own string syntax`

- **Defect, reproduced:** `.dart` maps to the C-like syntax at `file_kind.rs:131-132`,
  where `'` is a character literal, checked at `scanner/literals.rs:205-208` before the triple quote test.
  The text of a `'''` string is reflowed, and with `-T` a `//` inside a single quoted string splits the line.
- **Test first:** a `'''` string holding `//` lines stays unchanged,
  and `var a = 'see // here';` stays unchanged with the trailing rule on.
- **Fix:** a Dart entry in the string syntax table with single and double quoted strings,
  triple quoted multi-line strings,
  and raw strings, keeping the C-like comment syntax.
- **Also:** list Dart in the supported kinds of `crates/slb/README.md`.

2.6 `slb: keep non-breaking spaces when a line is rewrapped`

- **Defect, reproduced:** `chunk_end` at `crates/slb/src/tokenizer.rs:217-234` ends a token at any `char::is_whitespace`,
  and `join_tokens` at `reflow.rs:244-255` writes a plain space.
  U+00A0 between "10" and "km" becomes U+0020 and may become a break point.
- **Test first:** a two line Markdown paragraph with U+00A0, checked by bytes after fix mode.
- **Fix:** U+00A0, U+2007, and U+202F are part of a token, not a separator.
- **Also:** add a property to the slb property tests that the non-space characters
  and the no-break characters of a paragraph survive a reflow in order.

2.7 `slb: keep a GitHub alert marker on its own line`

- **Defect, reproduced, only with `-j`:**
  `pack_sentences` at `crates/slb/src/rewording.rs:92` and `:143` joins `> [!NOTE]` with the line below it,
  and GitHub then no longer renders the alert.
- **Test first:** the two line alert with `-j` must stay unchanged, for "NOTE", "TIP", "IMPORTANT", "WARNING", and "CAUTION".
- **Fix:** classify a blockquote line that holds only an alert marker as a hard break in `markdown.rs:537-607`.

### Phase 3: track-rename and qtorrent

3.1 `track-rename: take the Serato directory from the run config`

- **Defect, reproduced, Unix only:**
  `failed_rename_does_not_stop_the_following_tracks` is a unit test at `track_renamer.rs:1315-1353`.
  It sets `test_mode = false` and produces two tracks with the same name.
  `write_duplicates_crate` at `:853-941` then resolves `~/Music/_Serato_/Subcrates` itself,
  so `cargo test` on a Mac with Serato rewrites the developer's real `Duplicates.crate`.
- **Seen in practice:** with `CLI_TOOLS_SERATO_SUBCRATES` set to a scratch directory, the test wrote a crate there.
  The real `Duplicates.crate` on the Mac of the second check held 98 tracks, all of them below temporary directories.
- **Do not reproduce this against the real directory.** Use the variable, which wins over the home directory.
- **Fix first, as the seam:** the run `Config` gets a `serato_subcrates` field of type `Option<PathBuf>`.
  The binary fills it from `serato_crate::default_subcrates_directory()`,
  `Config::new_for_tests` sets `None`, and `write_duplicates_crate` reads only the field.
- **Tests:** with the field set to a `TempTree` directory, a run with two same named tracks writes the crate there.
  With `None`, the same run writes nothing.
  Both run on every platform, so the crate write is covered in process for the first time.
- **Also:** `tests/trackprint_cli_tests.rs` sets `CLI_TOOLS_SERATO_SUBCRATES` to an empty string for every run,
  as `AGENTS.md` asks of all track-rename binaries.

3.2 `track-rename: do not report an overwritten file as its own duplicate`

- **Defect, traced:** with `--overwrite`,
  `Artist  - Song.mp3` is renamed over `Artist - Song.mp3` at `track_renamer.rs:621-672`.
  The second track still has that path, is processed again, and lands under the same name at `:372`.
  The summary lists one path twice and `merge_tracks` at `src/serato/serato_crate.rs:140-144` adds it to the crate twice.
  `processed_files.remove` at `:671` also drops same named tracks of other directories, hiding a real duplicate.
- **Test first:** a unit test with both files and `--force --overwrite` expects no duplicates and one file.
  A second test with a third same named track in another directory expects that pair to be reported.
- **Fix:** remember the paths a rename replaced and skip a later track at such a path.
  Remove only the replaced track from `processed_files`.
  Make `add_tracks` and `merge_tracks` ignore a path repeated within one call.

3.3 `track-rename: keep the value of a frame when an empty duplicate follows it`

- **Defect, traced:** `decode_frames` at `crates/track-rename/src/id3_frames.rs:237-251` inserts each frame with `tag.insert`,
  which replaces an earlier frame of the same id.
  A `TPE1` "Artist" followed by a `TPE1` whose body is one zero byte reads as an empty artist,
  and the real value is lost on the next write. `TALB`, `TKEY`, `TBPM`, and `TCON` behave the same.
- **Test first:** a unit test in `id3_frames.rs` with those two frames expects `artist() == Some("Artist")`,
  and a round trip test in `tests/test_tag_roundtrip.rs` expects the value after a write.
- **Fix:** an empty text frame never replaces a non-empty frame of the same id, as lofty's whole tag reader does.

3.4 `qtorrent: number torrent files without the padding files`

- **Defect, traced in this repository:**
  `Torrent::files` at `crates/qtorrent/src/torrent.rs:186-210` numbers every list entry,
  and `File` at `:83-90` does not read `attr`.
  qBittorrent numbers files without the BEP 47 padding files that hybrid torrents carry,
  so `-e nfo` on a multi-file hybrid torrent sets the wrong file to "do not download" and reports success.
- **Confirm first:** add a multi-file hybrid torrent with padding files to `tests/fixtures`,
  add it paused to a local qBittorrent, and compare `GET /api/v2/torrents/files` with the list of `qtorrent`.
  Record the result in the commit body.
- **Test first:** a unit test that parses the fixture expects the real files numbered from zero with no padding entry,
  and a test against `src/test_server.rs` expects the priority request to carry the index of the `.nfo` file.
- **Fix:** read `attr`, leave entries whose `attr` contains "p" out of `files()`, and number the rest.
  The multi-file test at `:434-449` then counts real files only.

3.5 `qtorrent: check the file names before setting priorities`

- **Why:** the index mapping of task 3.4 depends on the server numbering, which a later qBittorrent version may change.
- **Test first:** the test server returns a file list whose entry at an excluded index has another name.
  The add must leave the torrent paused and report which file did not match.
- **Fix:** in `crates/qtorrent/src/add/file_updates.rs:165-196`,
  each excluded index is sent only when the server file at that index ends with the expected relative path.
  `excluded_indices_exist` at `:218-221` becomes that comparison.

3.6 `track-rename: stop rewriting the German word "Im"`

- **Defect, pinned by a test:**
  the rule `(?i)\bIm\b` at `crates/track-rename/src/formatting.rs:141-142` turns "Tief Im Westen"
  into "Tief I'm Westen", and `tests/test_formatting.rs:650-655` lists that as the correct title.
- **Needs a decision,** see [Open decisions](#open-decisions). The recommended change removes the rule.
- **Test first:** correct the expected title to "Tief Im Westen" and add
  "Im Nin'alu" by Ofra Haza and one more real German title.
  Keep an English "I'm" title that is already spelled correctly.

### Phase 4: dots

Run `cargo bench --bench format -- --quick` before and after both tasks,
and the dots fuzz target for five minutes after the phase.

4.1 `dots: match a prefix or suffix label only as whole tokens`

- **Defect, reproduced:** `apply_prefix` at `crates/dots/src/format.rs:427-440`
  and `apply_suffix` at `:332-346` use `contains`,
  `replacen`, and `starts_with` on the raw name.
  `--prefix Art` turns `Modern Artists Talk.mp4` into `Art.Modern.ists.Talk.mp4`,
  `--suffix Art` turns `Artists Talk.mp4` into `ists.Talk.Art.mp4`,
  and `--suffix Art` is not applied to `Modern Artists Talk.mp4` at all.
  `format/label.rs:3-6` documents whole token matching.
- **Test first:** the three names above as unit tests, the same through the CLI with `-p`,
  and the `-b` form inside a directory named "Art".
  Expected: `Art.Modern.Artists.Talk.mp4`, `Artists.Talk.Art.mp4`, and `Modern.Artists.Talk.Art.mp4`.
- **Fix:** both functions find and remove the label with the token matcher of `format/label.rs`.
- **Also:** keep `apply_prefix_handles_existing_leading_and_middle_prefix` at `format.rs:1881-1887` passing.

4.2 `common: do not read text with spaces as a file extension`
and `filemove: number names with spaces after a dot at their end` (filemove branch)

- **Defect, reproduced:**
  `get_normalized_file_name_and_extension` at `crates/common/src/paths.rs:55-67` splits at the last dot,
  so the extensionless `Dr. Strangelove 1964` becomes `Dr. strangelove 1964`
  through `formatted_filepath` at `crates/dots/src/rename.rs:728-751`.
- **The same defect in filemove, reproduced:**
  `numbered_path` at `crates/filemove/src/conflict.rs:139` splits with `file_stem` and `extension`,
  also for directories, which have no extension.
  Copying the directory `Dr. Strangelove 1964` beside itself gives `Dr (2). Strangelove 1964`,
  and the file `Vol. 2 notes` gives `Vol (2). 2 notes`.
- **Test first:** a unit test in `common` for the split, and a dots CLI test expecting `Dr.Strangelove.1964`.
  In filemove, unit tests expecting `Dr. Strangelove 1964 (2)`, `Vol. 2 notes (2)`,
  and `v1.2 (2)` for a directory named `v1.2`, while the file `movie.mkv` still gives `movie (2).mkv`.
- **Fix:** a tail that holds whitespace is part of the name, and the extension is empty.
  Put the rule in one `common` function that both callers use.
  `numbered_path` also needs to know whether the item is a directory, which its callers do.
- **Also:** the property test at `conflict.rs:350` compares `Path::extension`,
  so change it to compare the extension of the shared function.
- **Checks:** the function is shared, so run the tests of dots, qtorrent, and vres, and the whole workspace.
  Run `cargo bench --bench lib -- --quick`.

### Phase 5: filefind

Read `crates/filefind-common/AGENTS.md` and `crates/filefind-daemon/AGENTS.md` before this phase,
and update them where a task changes what they describe.

5.1 `filefind-common: skip a queued removal of a path that exists again`

- **Defect, traced:** `apply_removal` at `crates/filefind-common/src/index_updates.rs:543-571` deletes the entry,
  or the whole subtree, without looking at the disk.
  A tool that removes a file and publishes a new one at the same path, such as an in place conversion,
  loses the live entry when the queue drains after the daemon has indexed the new file.
  The moves have guards at `:800` and `:832`, and the module documentation at `index_updates.rs:9`
  and `index_queue.rs:12` calls every change idempotent.
- **What `PathChange::Created` changes:** a removal followed by a creation of the same path ends with the entry,
  since the queue applies them in order.
  Only filemove reports creations, so every other tool still needs the guard.
- **Test first:** with `IndexFixture`, index a file, queue its removal, create the file again, and drain.
  The entry must stay. The same for a directory with children.
  A removal of a path that is gone still deletes the entry, and a removal on an unreachable drive still deletes it.
  Add the batch a filemove move sends, the moved files and then the removal of the emptied source directory,
  with the source directory created again before the drain.
- **Fix:** look the entry up first, and probe the disk only when it is indexed.
  Skip the removal when `symlink_metadata` finds the path and its kind, file or directory, matches the change.
  Any probe error, `NotFound` included, applies the removal, so offline drives behave as they do today.
- **Limit the cost:** the probe runs inside the write transaction, and a dead share can block it for a long time.
  After a probe fails with anything but `NotFound`, do not probe that volume again in the same drain.
- **Limit to document:** the old children of a directory that was created again stay until the next scan.
- **Also:** a batch that removes a path and then moves another file onto it must still end with the moved entry.
  Update both module documentation comments and `crates/filefind-common/AGENTS.md`.
  Run `cargo bench --bench index_updates -- --quick`, since a removal of an indexed path gains one metadata read.

5.2 `filefind-common: match a mapped share only at a path component`

- **Defect, traced:**
  `resolve_unc_to_mapped_path` at `crates/filefind-common/src/lib.rs:629-633` strips the
  share prefix with `strip_prefix_ignore_case` at `:654-665` and no boundary check.
  A mapping of `\\nas\home` to "X:" turns `\\nas\homes\alice\movie.mkv` into `X:s\alice\movie.mkv`,
  and `find_map` over a `HashMap` picks any of several nested mappings.
- **Test first:** the `homes` path stays unmapped, and with mappings for `\\nas\media`
  and `\\nas\media\tv` a path below the second always maps through the longer one.
- **Fix:** the remainder after the prefix must be empty or start with a separator, and the longest matching share wins.
- **Also:** the test at `lib.rs:1056-1064` expects `\\nas\ȺȺ.txt` to become `X:Ⱥ.txt`, which is this defect.
  Keep its purpose, a prefix whose byte length changes when lowercased, with an input that ends at a component.

5.3 `filefind-common: restore the default excludes for a daemon section without them`

- **Defect, traced:** `exclude` at `crates/filefind-common/src/config.rs:74-76` has a bare `#[serde(default)]`,
  while `impl Default for DaemonConfig` at `:315-333` lists directories such as `C:\Windows`.
  A `[daemon]` table that sets only `paths` gets an empty list.
  The index then also takes files that filemove copies below such a directory,
  since `apply_creation` in `index_updates.rs` follows the same rules.
- **Test first:** extend `test_load_partial_config_file` at `:738-761` to expect the default list,
  and add a case where `exclude = []` gives an empty one.
- **Fix:** a named default function, as `scan_interval_seconds` has.
- **Also:** compare every field of the daemon, CLI, and web sections with its `Default` value
  and fix any other field with this trap in the same commit.

5.4 `filefind-common: report excluded directories as not covered by the index`

- **Defect, traced:** `crates/filefind-common/src/index_read.rs:86-100` decides coverage from the volume
  and its online state only.
  dupefind in index mode, at `crates/dupefind/src/bin/dupefind/index_source.rs:83-90`,
  finds nothing below a directory the daemon excludes and never walks it.
- **Test first:** a config with an excluded directory.
  A root inside it is returned as not covered,
  and a root above it is covered with the excluded directory listed among the roots the caller walks.
- **Fix:** apply the `exclude` rules of `scope.rs` when sorting roots into covered and not covered.
- **Limit to document:** files that only `exclude_patterns` leaves out cannot be listed without a walk.
  State this in `crates/filefind-common/AGENTS.md` and in the index mode section of `crates/dupefind/README.md`.

5.5 `filefind-web: reject an unknown category filter`

- **Defect, traced:** `crates/filefind-common/src/memory_index/web_search.rs:231` parses the category with `and_then`,
  so `category=videos` turns the filter off and the search returns the whole index.
- **Test first:** a route test expects 400 for an unknown category,
  and an index test expects no results for a filter whose category does not parse.
- **Fix:** validate the category in `crates/filefind-web/src/routes/dto.rs:249-253`,
  and make an unparsed category match nothing in the index query.
- **Also:** check that the dashboard sends only the accepted names.
  If the TypeScript changes, run the three Bun commands from `AGENTS.md`.

5.6 `filefind-daemon: watch a path again after its watch has died`

- **Defect, code path traced:** notify 9.0.1 unwatches a path after a fatal read error or a failed re-arm.
  The error callback at `crates/filefind-daemon/src/watcher.rs:161-182` only sets `rescan_needed`,
  and `ensure_watches` at `:249-283` skips every path still in `registered_paths`, which is never pruned.
  A share that disconnects once is updated only by the hourly scan until the daemon restarts.
  The changes that tools queue, copies by filemove included, still arrive. Changes by anything else do not.
- **Confirmed in the notify source:** each such error carries the watched path.
  The other way a watch dies is the remove event for the root of task 1.7, so do that task first.
- **Test first:** drive the error callback with an error for one registered path, then call `ensure_watches`.
  The path must be registered again and `registered_watch_count` must have dropped in between.
  The same for a remove event of the root.
  Add a small trait over the watcher if the existing tests have no seam for this.
- **Fix:** the callback removes the failed paths from `registered_paths`, or all of them when the error names none.
  Log one warning per path until it registers again, so a share that rejects change notifications does not log every hour.
- **Avoid a scan loop:**
  `has_unregistered_paths` at `watcher.rs:287` makes `daemon.rs:442-448` rescan every 5 to 60 seconds
  while a path is unregistered.
  A share that accepts a watch and then kills it would be scanned again every minute.
  A path whose watch died does not count there, and registers again with the periodic scan.
  Add a test that a dead watch does not turn on the short interval.
- **Also:** update the watcher section of `crates/filefind-daemon/AGENTS.md`.

5.7 `filefind-daemon: resolve a directory moved out of scope through the index`

- **Defect, traced:**
  `handle_out_of_scope_change` at `crates/filefind-daemon/src/daemon.rs:945-978` looks only in `path_cache`.
  The sibling handlers at `:856-861`, `:923-928`, and `:1120-1125` fall back to `get_path_by_mft_reference`.
  A directory indexed by a walk and then moved out of scope keeps its subtree in the index.
- **Test first:** a copy of `test_usn_directory_moved_out_of_scope_removes_indexed_subtree` at `:2015-2056`
  that indexes the directory without seeding the cache by hand.
- **Fix:** the same fallback as the siblings.

### Phase 6: other tools and shared crates

6.1 `common: stop the unit tests from using the real trash`

- **Defect, reproduced:** two unit tests at `crates/common/src/lib.rs:1242-1272` call `trash_or_delete`,
  which reaches `move_to_trash` at `paths.rs:463-493`.
  They are `deletes_local_file` and `deletes_local_directory_without_parent_side_effects`.
  Every test run leaves files in the Recycle Bin or the Trash of the developer.
- **Fix:** `trash_or_delete` calls a private function that takes the trash operation as a parameter,
  and the tests pass one that removes the path.
- **Test:** the two tests keep their assertions and add one that the injected operation ran.
- **Also:** search the tests of every crate for `move_to_trash`, `trash_or_delete`, and `trash::delete`,
  and give any other in process caller the same treatment. List what was found in the commit body.
  The callers to check are in dirmove `unpack.rs`, qtorrent `add.rs`, dupefind `tui/actions.rs`, vres `cli.rs`,
  rxrename `main.rs`, vconvert `file_disposal.rs`, filefind-web `actions.rs`, and track-rename `track.rs`.
  filemove does not use the trash.

6.2 `common: report and finish a batch rename rollback`

- **Defect, traced:** `rollback_staged` at `crates/common/src/batch_rename.rs:441-445` discards restore errors,
  and a failed `restore_staged` near `:268` returns before the remaining items are rolled back.
  A chain such as `a.txt` to `b.txt`
  and `b.txt` to `no_such_dir/c.txt` leaves the old `b.txt` at `b.txt.batch-rename-tmp` with no mention in the error.
- **Test first:** that chain in a `TempTree`.
  The error must name the stranded file, and every other item must be back in place.
- **Fix:** the rollback visits every item and adds each failed restore, with both paths, to the returned error.
- **Note:** `BatchRenamer` has no caller in the workspace, so this only affects library users.

6.3 `common: add a staged output file that keeps normal permissions`

- **Defect, traced, Unix only:**
  vconvert stages outputs with `tempfile_in` at `crates/vconvert/src/convert/operations.rs:492-503`
  and publishes them at `:346-367` and `crates/vconvert/src/convert/file_disposal.rs:87-116`.
  thumbs does the same at `crates/thumbs/src/thumbnail.rs:416-421` and `:437-445`.
  tempfile creates the file with mode 0600, so converted videos and thumbnail sheets are owner only on macOS and Linux.
- **Change:** extend `create_unique_sibling_file` at `crates/common/src/file_handling/copy.rs:259`,
  which already creates files with the normal mode under the umask.
  It appends its extension to the name, while ffmpeg picks the container from the last extension,
  so the new form takes a prefix and a suffix.
  Wrap it in a guard that removes the file unless it is published, as `StagedCopy` in `staged_copy.rs` does.
- **Do not change** `StagedCopy` or its users. filemove gives its copies the permissions of the source.
- **Checked and left alone:** `write_staged` at `crates/track-rename/src/tags.rs:545` also uses `tempfile_in`,
  but `fs::copy` then gives the staged file the mode of the track.
- **Test:** a `#[cfg(unix)]` test that the staged file has the mode a plain `File::create` gives in the same directory,
  and one that a dropped guard leaves nothing behind.

6.4 `vconvert: publish outputs with normal permissions` and `thumbs: publish sheets with normal permissions`

- Two commits, one per crate, each replacing the `tempfile_in` calls named in task 6.3 with the helper.
- **Test first:** a `#[cfg(unix)]` test per crate with a fake `ffmpeg` from `fake_tool`,
  expecting the output mode to match a newly created file.
  A file replaced in place keeps the mode of the file it replaces.
- **Limit:** these tests run on macOS and in CI only, see [Platforms](#platforms).

6.5 `vconvert: describe the minimum resolution as the code applies it`

- **Defect, traced:** the help at `crates/vconvert/src/bin/vconvert/main.rs:137`
  and `cli-tools.toml:290` say "either width or height",
  while `classification.rs:238-239` compares `equivalent_height` from `bitrate_limit.rs:164-168`,
  so 1920x800 passes a minimum of 1000.
  The tests show the code is intended.
- **Change:** the help text, the example config comment, and the usage block
  and config example at `README.md:581` and `:650`, taken from `cargo run --bin vconvert -- -h`.
  No behavior change, so no new test.

6.6 `visaparse: neutralize formula cells in the CSV exports`

- **Defect, traced:** `escape_csv_field` at `crates/visaparse/src/export.rs:288-295`
  and `crates/visaparse/web/src/table.ts:68-80` write a merchant name that starts with "=", "+", "-", or "@" as is,
  and a spreadsheet runs it as a formula.
- **Test first:** a statement row with the merchant `=1+1`, exported from Rust and from the report table.
  The cell must start with an apostrophe. Negative amounts must stay numbers.
- **Fix:** prefix text columns with an apostrophe
  when they start with one of the four characters, a tab, or a carriage return.
  Amount and date columns are not touched.
- **Checks:** the three Bun commands from `AGENTS.md`, since the TypeScript changes.

6.7 `rsorder: keep a macro above its use through another macro`

- **Defect, reproduced:** `tokens_invoke_macro` at `crates/rsorder/src/rank.rs:493-512` sees a macro as used only
  when its name is followed by "!".
  `seven` in `apply!(seven)` is missed, `rsorder -f` moves `fn entry` above `macro_rules! seven`,
  and `rustc` rejects the result with "cannot find macro `seven`".
  `verify_macro_order` at `fix.rs:257-281` uses the same test and passes.
- **Test first:** the file from the review as a fix test that also compiles the result,
  beside `macro_reexports_keep_local_macro_rules_as_a_barrier_and_still_compile` at `fix.rs:657`.
- **Fix:** a local `macro_rules!` name that appears as an identifier inside the tokens of any macro call counts as used there.
- **Checks:** `cargo bench --bench rsorder -- --quick`,
  and `cargo run --bin rsorder -- -x crates/slb/tests/fixtures crates fuzz` must still report nothing.

6.8 `rsorder: leave a comment that closes an item with that item`

- **Defect, reproduced, partly by design:**
  `unit_piece` at `crates/rsorder/src/fix.rs:142-186` gives every comment between two items to the item below.
  `// end of a` directly under `fn a` ends up above another function.
- **Needs a decision,** see [Open decisions](#open-decisions).
  The recommended rule covers only a comment that directly follows an item with no blank line
  and has a blank line after it.
- **Test first:** the `b.rs` case from the review,
  and `banner_comments_move_with_the_item_below_them` at `:347-354` unchanged.

6.9 `rsbump: read git state without taking the index lock`

- **Defect, unconfirmed but cheap to rule out:**
  `has_changes_for_pathspecs` at `crates/rsbump/src/project.rs:571-579` runs `git status` outside `commit_lock`,
  and `build_command` at `:1081-1092` does not set `GIT_OPTIONAL_LOCKS`.
  A status of one project can hold `.git/index.lock` while another project of the same repository commits.
- **Test first:** a unit test that the command built for a read only git call carries `GIT_OPTIONAL_LOCKS=0`.
- **Fix:** set the variable for the status and diff calls.

### Phase 7: unconfirmed findings

Each task starts by trying to reproduce the finding.
A reproduced finding is fixed in the same task with its test.
A finding that does not reproduce is removed from this plan with one line saying what was tried.

7.1 `filefind-cli: accept a move the daemon has already indexed`

- **Claim:** in `crates/filefind-cli/src/mover.rs:1085-1112` and `:849-883`, `reconcile_moved_entry` returns `Ok(false)`
  when the daemon applied the rename first, and `rollback_unreconciled_move` at `:1116-1155` undoes a move that succeeded,
  with "Source path was absent from the index".
- **Reproduce:** with `IndexFixture`, move the entry in the index to the destination before the reconcile step runs.
- **Fix if it reproduces:** `Ok(false)` is a success when the index already holds the destination entry.
- **filemove:** its phase 8 moves this mover to the shared engine and ports the tests, so land this test before it.

7.2 `db: wait for a database that another process is creating`

- **Claim:** `inspect_database_file` at `crates/db/src/store.rs:76-113` reads the file without a lock,
  so a second process on macOS or Linux can see a partly written header and refuse to open the database.
- **Why it matters more:**
  the filemove terminal command, the GUI it starts,
  and the Explorer extension can all be the first to open `cli-tools.redb`, within the same second.
- **Reproduce:** a test that starts several child processes opening a new database at the same time, run on macOS.
- **Fix if it reproduces:** retry the header check for a short bounded time before refusing.

7.3 `db: tell the holder when its lease was lost`
and `filemove: check the locks before publishing a file` (filemove branch)

- **Claim, traced:** `prune_stale_locks`
  and `is_lock_live` at `crates/db/src/locks.rs:884-926` prune a lease past its 120 second lifetime even
  when its process is alive on the same host, for example after sleep.
  `spawn_heartbeat` at `:755-781` ignores every error,
  and `refresh_heartbeat` skips entries it does not own, so the holder is never told.
- **Why it matters more:** a filemove job can hold its locks while the computer sleeps in the middle of a large file.
  Another tool can then take the file, and filemove still publishes its copy and removes the source.
- **Needs a decision,** see [Open decisions](#open-decisions).
- **Test first:** in `db`, a guard whose lease has expired and was taken by another owner reports that it is lost,
  and a guard whose lease is current reports that it is held.
  In filemove, a job whose lock is taken by another owner between the copy and `finish_file` must fail
  that file, remove the staged copy, and keep the source and the old target.
- **Fix:** `FileLockGuard` gets a method that reads the database and says whether every path is still its own.
  It reads on demand, since the heartbeat thread may not have run yet after a wake up.
  `finish_file` at `crates/filemove/src/transfer.rs:426` calls it before it publishes over a target
  and before it removes a source,
  and `finish_interrupted_file` at `:483` calls it before it removes a source.
  The guard exists already as the `_guard` field of `LockedBatch`, and has to reach both functions.
- **Limit the cost:** small files share one guard, so skip the read when the last one is a few seconds old.
  Measure that with the wall clock, since `Instant` stops during sleep on some platforms.
  Run `cargo bench --bench locks -- --quick` and `cargo bench --bench transfer -- --quick`.

7.4 `vconvert: reject unknown keys in the bitrate tiers`
and `filemove: reject unknown keys in the drive type limits` (filemove branch)

- **Confirmed:** the `[vconvert]` and `[filemove]` sections use `deny_unknown_fields`, as most tools do,
  so these two nested tables are an oversight.
  The trackrename section and `filefind.toml` accept unknown keys, and are not changed here.
  `BitrateTiersConfig` at `crates/vconvert/src/bitrate_limit.rs:30-44` was read,
  and `LimitOverrides` at `crates/filemove/src/drives.rs:45` was reproduced.
  The key `thread` below `[filemove.drive_types.ssd]` is accepted without a word,
  while the same key directly below `[filemove]` is an error.
- **Test first:** per crate, a config with a mistyped key expects an error that names the key.
- **Fix:** add `deny_unknown_fields` to both. Land the filemove half before its settings window writes this table.

7.5 `vres: count a skipped reservation as a failure`

- **Claim:** the reservation skip at `crates/vres/src/cli.rs:240-247` is not counted in `counts.failed`,
  so the summary and the exit status report success.
- **Reproduce:** a CLI test with two files that resolve to the same target name.

7.6 `xtask: isolate the CLI tests from CARGO_TARGET_DIR`

- **Claim:** `run_xtask` at `crates/xtask/tests/xtask_cli_tests.rs:179` does not remove `CARGO_TARGET_DIR`,
  so a developer who sets it has `xtask clean` tests look at the real target directory.
- **Reproduce:** run the clean tests with the variable set to a scratch directory and check that it is untouched.
- **Fix if it reproduces:** `env_remove` in the helper.

### Phase 8: full verification

8.1 Run the complete checks as in `.agents/commands/all-checks.md`, and fix what they find:

- `cargo clippy --fix --allow-dirty --workspace`, the same with `--tests`, then `cargo fmt`.
- `cargo clippy --workspace --all-targets -- -Dwarnings`.
- `cargo build --workspace` and `cargo check -p filefind-common --no-default-features`.
- `cargo nextest run --workspace` and `cargo test --workspace --doc`.
- `cargo run --bin rsorder -- -x crates/slb/tests/fixtures crates fuzz`, `slb` on every touched file,
  and `prek run --all-files`.
- The three Bun commands, since tasks 5.5 and 6.6 touch the web sources.
- `bash fuzz.sh`, and `./mutants.sh --diff` for the phases that changed pure logic.
- `./mutants.sh --target filemove` and the `transfer` and `index_updates` benches,
  when phase 9 of the filemove plan has not run after the last fix.
- `PROPTEST_CASES=20000 cargo test --workspace property`.

8.2 Run the tests on both macOS and Windows, since each has branches that the other cannot compile or run.
[Platforms](#platforms) lists the tasks. Report a task as not verified until the run on its platform has happened.
Check that the size and time of the real `Duplicates.crate` on the Mac are the same before and after the run.

8.3 Run the release binaries once more on the scratch inputs of the review
and confirm each reproduced defect is gone: the dots names, the CMake tree, the slb files, the rsorder macro file,
the unreadable MP3 run twice, and the filemove copies of `Dr. Strangelove 1964` and `Vol. 2 notes` beside themselves.

## Open decisions

- **Ownership of the filemove commits.**
  Tasks 0.1 and 0.2 and the filemove halves of 4.2, 7.3, and 7.4 change files that the other machine is working on.
  Recommended: do them on the `filemove` branch between its phases, and everything else on `code-review-fixes`.
  The other choice is to do everything here and merge often.
- **Task 3.6, the "Im" rule.** The rule cannot tell the English "Im" from the German word.
  Recommended: remove the rule, since a wrong apostrophe written into a tag is worse than a missing one.
  The other choice is to keep it and accept the German titles as wrong.
- **Task 6.8, comments between items.** Recommended: only a comment that closes the item above stays with it.
  A file header separated by a blank line would still move with the item below,
  because it cannot be told apart from the banner comments that move on purpose today.
  Moving the header rule too would change the tested banner behavior.
- **Task 7.3, expired leases.** Recommended: keep pruning by lifetime, since a process id can be reused,
  and let the holder check its lease before it replaces or removes a file.
  A failing heartbeat alone is not enough, since the thread may run only after the file was published.
- **Task 1.1, a stray cache with an outside source directory.**
  A cache made by `cmake ../other` inside a source directory still looks like a build directory after the fix.
  Recommended: accept this, since `CMakeFiles` and the recorded source directory are all CMake leaves behind.

## Out of scope

These came up in the review as questions, not as findings, and this plan does not change them:

- The dashboard sends no `X-Frame-Options` or `frame-ancestors` header.
- An empty `FILEFIND_IPC_PATH` counts as set in `crates/filefind-cli/src/query.rs:49`.
- An empty `database_path` in `filefind.toml`.
- The visaparse table migration ignores an open error before deleting the legacy tables, at `database.rs:455-521`.
- The form of Serato crate paths on Windows, and the top level crate tags that a rewrite of `Duplicates.crate` drops.
- The bencode nesting limit of qtorrent on the 1 MB main thread stack of Windows.
- The fuzz targets do not cover `ByteSet`, `ByteBitmap`, the newline index, or the Serato parsers.
- The parts of the workspace the review did not read: most test modules, the benches,
  slb `line_breaks.rs` and `scanner/jsx.rs`, and the dupefind TUI rendering.

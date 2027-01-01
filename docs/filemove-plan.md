# One engine for moving files

Phases 0 to 7 of the filemove plan are done, and phase 9 verified them.
They added the copy and move engine, the `filemove` command, the queue window, and the Explorer integration.
[filemove-explorer.md](filemove-explorer.md) describes the integration,
and the architecture is in the root `AGENTS.md` and `crates/filemove-gui/AGENTS.md`.

This plan is phase 8, which brings the older file movers of the workspace onto the same primitives.

## Goal

- One implementation in `cli-tools-common` for each step of moving a file:
  the rename, the staged copy, the comparison with the source, the publishing, the removal of the source,
  and setting an existing target aside.
- Every tool that moves files to another drive verifies and flushes the copy before it deletes the source.
- The tools keep their commands, their output, their prompts, and the rules about which file goes where.
- No test is dropped. A test moves to the crate that owns the behavior it checks.

The tools do not get the job queue, parallel transfers, or the pipeline settings of filemove.
See [Out of scope](#out-of-scope).

## What exists

### Implementations of the same step

| Step | Implementations today |
| --- | --- |
| Copy to a temporary sibling | `StagedCopy` in `common/src/file_handling/staged_copy.rs`, used by filemove. `copy_file_for_move` in `common/src/file_handling/copy.rs`, used by `move_file_by_copy`. `copy_file_inner` in `dirmove/src/mover.rs` |
| Compare the copy with its source | `copy_matches` in `filemove/src/transfer.rs`. `verify_copied_file` in `dirmove/src/mover.rs`. A size check in `filefind-cli/src/mover/transfer.rs`. None in `filefind-web/src/actions.rs` and `dirmove/src/unpack.rs` |
| Publish and remove the source | `StagedCopy::publish` with `remove_copied_source`. `publish_copy` in `common/src/file_handling.rs`. The end of `move_single_file_by_copy` in dirmove |
| Accept a rename that moved the file but reported an error | `move_single_file` in dirmove and in filefind-cli, with different rules. None elsewhere |
| Recognize a move to another device | `ErrorKind::CrossesDevices` in `common` and dirmove. Raw codes 17 and 18 on every platform in filefind-cli |
| Recreate a symbolic link | `copy_symlink` in `common`, `move_symlink_via_temp` in dirmove |
| Set an existing target aside and restore it | `rename_over_staged_target` in `common`. `stage_destination_backup` and `restore_destination_backup` in filefind-cli. `replace_input_with_output` and `rename_over_existing_target_with` in `vconvert/src/convert/file_disposal.rs`. `replace_and_trash_backup` in `rxrename/src/main.rs`. `move_directory_with_staging` in `dirmove/src/merge.rs` |
| Hash a file | `cli_tools_media::file_hash`, `hash_file` in `filefind-cli/src/mover.rs`, `read_back` in filemove |

### Differences that matter

| Behavior on a move to another drive | common | dirmove | filefind-cli | filefind-web | filemove |
| --- | --- | --- | --- | --- | --- |
| Contents compared | If the caller passes a verifier | BLAKE3 | Size | No | BLAKE3, size, or none |
| Copy flushed before the source is deleted | No | No | No | No | Yes |
| Creation time, attributes, and streams kept on Windows | No | No | No | No | Yes |
| Copies after a rename error of another kind | No | No | Yes, with a warning | No | No |
| Accepts a rename that moved the file with an error | No | Yes, for a file with contents | Yes, also for an empty file | No | No |
| Target replaced only once the copy is complete | Yes | Yes | Through its own backup | Yes | Yes |

The missing flush means that a power loss shortly after a move can lose both files.
The missing streams mean that a tagged or downloaded file loses data that a rename would keep.

## Design

### `file_handling/verified_move.rs` in `cli-tools-common`

Behind the `transfer` feature, which gains the `blake3` dependency.
Crates that only rename files do not pay for it.

- `CopyCheck` with `Hash`, `Size`, and `None`. It replaces the free form `CopyVerifier` callback.
- `HashedCopy`, a `StagedCopy` with the hash of the source bytes, when one was asked for.
  `HashedCopy::stage` copies the file and hashes the bytes that it reads.
  `HashedCopy::matches` reads the copy back and compares it.
  `HashedCopy::publish_and_remove_source` publishes it and removes the source if it is still the copied file.
  filemove needs these as separate steps, because it verifies one file while it copies the next.
- `move_file(source, target, options, progress) -> io::Result<MoveResult>` runs all steps.
  `MoveFileOptions` holds the `OverwritePolicy` and the `CopyCheck`.
  `progress` is a `CopyProgress`, so returning false stops the move and keeps the source.
- Every copy that ends with deleting its source is flushed first.
- A symbolic link is moved as a link, with the behavior that `move_symlink_via_temp` has.

### Renames that report an error after they worked

`rename_file` in the same module wraps `safe_rename`.
When the rename fails and the source is gone,
the move counts as done only if all of these hold:

- the target did not exist before the call,
- the target is a regular file now,
- it has the size that the source had before the call, and that size is not zero.

This is the rule of dirmove, which is the stricter one. An empty file proves nothing.
Anything else returns the original error with both paths in its text.

`safe_rename` already refuses to replace a file that appears during the call, but only on Windows.
Other platforms check first and rename afterwards.
`renameat2` with `RENAME_NOREPLACE` on Linux and `renamex_np` with `RENAME_EXCL` on macOS close that gap,
with the present behavior as the fallback for file systems that support neither.

### `file_handling/target_backup.rs` in `cli-tools-common`

`TargetBackup` moves an existing target into a hidden sibling directory under its own name.

- `TargetBackup::set_aside(target, extension)` creates it.
- `restore(self)` puts the target back. It never replaces an entry that appeared in the meantime,
  and its error names the place where the backup is kept.
- `dispose(self, remove)` hands the backup to a callback, which deletes or trashes it.
  A failure keeps the backup and names it.
- Dropping it without a decision keeps the backup, since the file in it may be the only copy.

It has no feature gate, since `safe_rename` itself uses it.

### What stays in the tools

- dirmove: the batch loop, `MoveObserver` with its events, `MoveReport`, and the preview.
- filefind-cli: planning, the prompt, the free space check, the index transaction with its rollback,
  and the replacement of identical files.
- filefind-web: the checks of requested paths, and its report.
- vconvert and rxrename: which file is replaced, what is trashed, and the messages.

## Before starting

- The tasks of [code-review-fixes-plan.md](code-review-fixes-plan.md) come first.
  Its task 7.1 fixes `reconcile_moved_entry` in `filefind-cli/src/mover.rs`, which task 8.8 edits around.
  Tasks 1.1 to 1.7 change shared file handling, so read them before 8.1.
- Work on a branch of its own.
- Record the tests of every touched crate with `cargo nextest list -p <package>` before the first task.
  Task 8.12 compares against that list.
- Save the baselines of the benches named in the tasks before the task that changes their code.

## Rules for every task

- One commit per task, with the summary in backticks and a short body that says what and why.
- A changed behavior starts with a test that fails on the old code.
  A pure move of code keeps the tests of the old place passing first, and moves them in the same commit.
- A test may only disappear when another test in the workspace checks the same case.
  The commit body names both.
- Before each commit run `cargo fmt`, clippy with `--all-targets -- -Dwarnings`, and nextest on the touched packages,
  `rsorder` and `slb` on the touched files, and the `prek` hooks.
  A task that touches `common` also runs clippy and nextest on the whole workspace.
- New code follows `AGENTS.md`, `.agents/rules/code-organization.md`, and `.agents/rules/comments.md`.
- Code behind `cfg(unix)` does not compile on Windows. Its CI job or a Mac has to confirm it before the task is done.
- Stage explicit paths. Do not amend or push.

## Tasks

### 8.1 `common: set an existing target aside in one place`

- Add `target_backup.rs`, and build `rename_over_staged_target` on it.
- The tests of `rename_over_staged_target_with` in `file_handling.rs` stay as they are and must pass unchanged.
- New tests: a restore after a failed step, a restore when another entry took the place, a disposal that fails,
  a drop without a decision, a symbolic link, a directory link on Windows, and a read-only file.
- The backup directory is created exclusively, and it is removed only when it is empty.

### 8.2 `common: move files with a verified and flushed copy`

- Add `verified_move.rs` with `CopyCheck`, `HashedCopy`, `MoveFileOptions`, and `move_file`.
- Port `update_hash` and `copy_matches` from `filemove/src/transfer.rs` as the implementation.
- Keep the long paths: every Windows call gets its path from `null_terminated_path` in `utils.rs`.
- Publish through `StagedCopy::try_publish`, which leaves the copy in place after an error,
  so a caller can try again while another program has the file open.
- Tests: each `CopyCheck` with a good copy, a copy that was corrupted before the comparison,
  a source that changed during the copy and one replaced after it, a stopped copy, each `OverwritePolicy`,
  a target directory, a symbolic link to a file, to a directory, and to nothing,
  and on Windows an alternate data stream, the creation time, and a read-only source.
- A test needs a second volume to reach the copy, so the steps
  after a failed rename are a function of their own that tests call directly, as `move_file_by_copy` is today.
- Bench: a case in `crates/common/benches/copy.rs` that moves one 1 GiB file by copy with each check.
  Record the cost of the flush in the commit body.

### 8.3 `common: accept a rename that moved the file despite its error`

- Add `rename_file` with the rule from the design.
- Take the rename as a parameter in the inner function, so tests can report an error after moving the file.
- Rename without replacing on Linux and macOS too, with the tests of `test_rename_without_replacing` on every platform.
- Port the four cases about a source that is gone from dirmove, and the matching ones from filefind-cli.

### 8.4 `filemove: use the shared verified copy`

- `TransferBackend::stage` and `read_back` stay, because the tests inject faults there.
  `start_file` and `finish_file` use `HashedCopy`, and the private hash helpers go away.
- `start_file` renames through `rename_file`.
- `finish_file` keeps retrying the publish with a lock check before each attempt.
  The tests in `test_publishing_a_copy_in_use` and the ones with long paths have to pass unchanged.
- `finish_interrupted_file` keeps its own comparison, since it has two files and no copy.
- Bench: `cargo bench --bench transfer` before and after. A slowdown above the noise blocks the task.

### 8.5 `common: build the older move functions on the verified move`

- `safe_move_file`, `safe_move_file_with_progress`, and `move_file_by_copy` become thin calls of the shared code.
  Their callers are dupefind, dirmove `unpack.rs`, filefind-cli, and filefind-web.
- Remove `copy_file_for_move` and `publish_copy` once nothing uses them.
- dupefind passes its verifier as `CopyCheck::Hash`.
- Every existing test of the three functions stays in `file_handling.rs`.

### 8.6 `dirmove: move files with the shared code`

- `move_single_file` calls `rename_file`, and then the staged steps.
  It reports `Copied` and `HashVerified` between them, so the output stays the same.
- Remove `copy_file_with_progress`, `copy_file_inner`, `verify_copied_file`, `remove_failed_destination`,
  `move_symlink_via_temp`, `is_cross_device_error`, and the symbolic link helpers.
- `unpack.rs` gains the hash comparison, since it deletes its sources like the mover does.
- Of the 43 tests in `mover.rs`, those of the batch loop, the events, the names, and the reservations stay.
  The tests of the removed functions move to `common` with the names of what they check.
- `copy_fallback_preserves_source_replaced_during_copy` is the most important of them.

### 8.7 `dirmove: set aside merge targets with the shared backup`

- `move_directory_with_staging` in `merge.rs` uses `TargetBackup` for the previous target.
- The rule that a failed removal of the source keeps both the copy and the backup stays.
- Files copied by `stage_dir_copy` are not compared today, and the source tree is deleted afterwards.
  Add the comparison of sizes and hashes for the staged tree before the deletion, with a test that corrupts one file.

### 8.8 `filefind-cli: move files with the shared code`

- Remove `mover/transfer.rs` apart from the mapping to `MoveError` and the progress bar, and fold it into `mover.rs`.
- Move with `CopyCheck::Hash` instead of comparing the size.
- Replace `DestinationBackup`, `stage_destination_backup`, and `restore_destination_backup` with `TargetBackup`.
  The rollback after a failed index update stays, and moves the file back with the same code.
- Replace the private `hash_file` with `cli_tools_media::file_hash::hash_file`.
- A rename error of another kind fails the move, see [Open decisions](#open-decisions).
- The 97 tests stay in the crate, except those of the raw error codes, which become tests of `rename_file`.
- `mover.rs` has 1300 lines of code before its tests.
  Split it afterwards by concern in a commit of its own, `filefind-cli: split the mover by concern`:
  planning and filtering, the index transaction, and printing.

### 8.9 `filefind-web: verify files moved to another drive`

- `move_single_indexed_path` uses `move_file` with `CopyCheck::Hash`.
- The disk path with its verbatim prefix for names that end in a space or a dot stays.
- A directory still moves only by a rename. The error for another drive says so.
- Test: the dashboard reports a copy that differs from its source as failed, and the source stays.

### 8.10 `vconvert: replace files through the shared backup`

- `replace_input_with_output` and `rename_over_existing_target_with` use `TargetBackup`.
- The order of the observer events is part of the contract, and the existing tests check it.
- The output is written next to its target, so nothing here copies across drives.

### 8.11 `rxrename: replace files through the shared backup`

- `replace_and_trash_backup` uses `TargetBackup`, and trashes the old file from `dispose`.
- The messages that name the backup stay as they are, since the tests and users rely on them.

### 8.12 `docs: describe the shared file moves`

- Check with `cargo nextest list` that no test is gone without the note that the rules ask for.
- Search for implementations that are left:
  `fs::rename` and `fs::copy` outside tests, `unique_sibling_path`, `CrossesDevices`, and raw code 17 and 18.
  Each remaining use has a reason, such as writing a config file.
- Update the module lists in the root `AGENTS.md`, the bench list, and the target presets in `.cargo/mutants.toml`.
- Guideline pass over every touched file, as in `.agents/commands/guidelines-review.md`.

### 8.13 Full verification

- `/all-checks all`: the clippy fixes, `cargo fmt`, `cargo clippy --workspace --all-targets -- -Dwarnings`,
  `cargo test --workspace`, and `./test.sh`.
- `./mutants.sh --target common`, `--target dirmove`, and `--target filemove`.
- The benches `copy`, `transfer`, and `dir_move` against their baselines.
- Between two real drives, with scratch files of 1 KiB, 100 MiB, and 5 GiB:
  dirmove, `filefind` with its move option, and a move from the dashboard.
  Compare the hashes, the times, and the streams afterwards.
- The same from a local drive to a network share, once with the share disconnected during the copy.
  The source must still be there.
- The tests that need a second volume, with `CLI_TOOLS_TEST_FAT_VOLUME` set.
- Fix every finding before calling the work done.

## Risks

| Risk | Answer |
| --- | --- |
| The flush makes moves of many small files to another drive slower | Task 8.2 measures it. The files are deleted afterwards, so the flush stays, and a batch flush is the fallback |
| Reading a copy back doubles the traffic on a share | dirmove already does it. filefind-cli and filefind-web get it with this plan |
| Copying streams to a share that refuses them | `copy_streams` handles this for filemove, and the share check covers the other tools |
| A shared function gains options for one caller only | A need of a single tool stays in that tool |

## Open decisions

| Decision | Recommendation |
| --- | --- |
| filefind-cli copies after any rename error, all others only for another drive | Fail like the others. A file that is locked or protected should not be copied and then fail to delete |
| Retries after transient errors for the other tools | Leave out. `with_retries` can move to `common` when a tool needs it |
| A `--verify` option for dirmove and filefind | Leave out. Both compare the contents always |

## Out of scope

- Sending the moves of dirmove or filefind to the queue of the window.
- Parallel transfers and the pipelined copy in the other tools.
- Sharing the locks and the index updates, which already go through `cli-tools-db` and `filefind-common`.
- Renames inside a directory, as in dots, flipdate, vres, and track-rename. They use `safe_rename` already.
- The writes of config and state files, which `write_atomically` covers.

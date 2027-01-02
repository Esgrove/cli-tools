# filemove review fixes plan

A plan for fixing the three findings of the `filemove` code review made on 2027-01-02 at commit `1e5e54c0`.
The review read the non-test code of `crates/filemove` and the parts of `common` that it uses.
It ran no tests, so every finding is traced and none is reproduced.
The work is meant to run on macOS, since the first finding only shows on Unix.

A second review the same day read the code of the window in `crates/filemove-gui` for its use.
It did not see the window running, so its layout claims are estimates. Task 4 holds what it found.

## Goal

- Each finding is reproduced by a test that fails before its fix, or dropped with the reason written down.
- No fix changes behavior outside its finding.
- No source file is ever removed or replaced by a fix. All three findings leave the sources alone today.
- Each window task changes one thing that a user sees, with a window test that shows it.

## How to read the tasks

- File and line references are from commit `1e5e54c0`. Find the function by name when the lines have moved.
- Each numbered task is one commit unless it says otherwise.
  The text in backticks after a task number is its commit summary,
  and every commit gets a short body saying what was wrong and what changed.
- "Traced" means the code was read from the trigger to the failure, and nothing was run.

## Rules for every task

- Write the reproducing test first, run it, and see it fail for the reason the finding gives.
  Then fix, and see it pass.
- Tests follow `AGENTS.md`: root-level `#[cfg(test)]` modules without nesting, `TempTree` for trees,
  and no output on the terminal.
- After each task run the scoped checks:

  ```shell
  cargo clippy --workspace --all-targets -- -Dwarnings
  cargo nextest run --workspace -E 'package(cli-tools-filemove)'
  slb crates/filemove docs/filemove-review-fixes-plan.md
  cargo run --bin rsorder -- crates/filemove
  ```

- A task of the window runs the same checks on its own crate, after reading `crates/filemove-gui/AGENTS.md`:

  ```shell
  cargo nextest run --workspace -E 'package(cli-tools-filemove-gui)'
  slb crates/filemove-gui
  cargo run --bin rsorder -- crates/filemove-gui
  ```

- Run the pre-commit hooks with `prek` for each commit.
- Stage with explicit paths, follow `.agents/rules/commit-messages.md`, and do not amend or push.
- Tick the task in this file in the commit that finishes it.

## Tasks

### 1. Symbolic links fail under hash verification on Unix (P2, traced)

`SystemBackend::stage` in [transfer.rs](../crates/filemove/src/transfer.rs) (lines 211 to 231)
stages a small source with `stage_file_copy` and then calls `read_through_cache(source, observe)` to hash it.
On Unix `stage_file_copy` recreates a symbolic link as a link, but `read_through_cache` opens the path,
which follows the link.

- A link to a directory fails the read with "Is a directory".
- A dangling link fails the open with "No such file or directory".
- A link to a regular file works, but the whole file behind it is read for a hash that is never compared,
  since `finish_file` skips the verification when `StagedCopy::source_identity` is `None`.

The trigger is a copy, or a move across volumes, with `verify = "hash"`, which is the default.
The file is reported as failed and its source stays.

- [x] **1.1** `filemove: test copying symbolic links with hash verification`

  Add the tests to the unit tests of `transfer.rs`, with `SystemBackend::default()` instead of `FaultyBackend`,
  since the defect is in the system backend.
  Create the links with `TempTree::try_symlink` and return early when it gives `None`.
  The existing `planned` helper reads the source with `fs::metadata`, which follows links,
  so these tests build their `PlannedFile` from `fs::symlink_metadata` and set `can_rename` to false.

  Cases, each for `Operation::Copy` and `Operation::Move`, each with `VerifyMode::Hash`:

  - A link to a directory. On Unix the target is a link with the same `read_link` value.
  - A dangling link. On Unix the target is a link with the same `read_link` value.
  - A link to a regular file. On Unix the target is a link, and on Windows it is a file with the same content.

  Every case expects `FileOutcome::Copied { verified: false }`, no `copy-tmp` file left in the target directory,
  and for a move a removed source link with the file or directory behind it untouched.
  Gate the assertions that need a link at the target with `#[cfg(unix)]`.
  Add one case to the pipeline tests that copies a tree holding a directory link with `SystemBackend`,
  next to `a_folder_link_is_renamed_on_the_same_drive`, gated to Unix, and expects no problems.

  The directory and dangling cases must fail on macOS before the fix.
  This commit holds the failing tests together with the fix of 1.2 when the hooks refuse a red commit.

- [x] **1.2** `filemove: hash only sources that are verified`

  In `SystemBackend::stage`, call `read_through_cache` only when the staged copy has a source identity:

  ```rust
  if let Some(observe) = observe
      && copy.source_identity().is_some()
  {
      read_through_cache(source, observe)?;
  }
  ```

  The hash of a link is never compared, so nothing else changes.
  Update the comment above the call to say that a link has no contents of its own.
  Check that the pipelined branch cannot see a link: it requires `metadata.is_file()` from `symlink_metadata`.

### 2. Options changed while a run starts are overwritten (P3, traced)

`Shared::settle_names` in [queue.rs](../crates/filemove/src/queue.rs) (lines 822 to 838)
builds the job with free names from `run.job`, the copy that `QueuedJob::start` took,
then replaces `queued.job` with it and stores it in the journal.
A `JobCommand::SetOptions` that arrives between `start` and `settle_names` changes `queued.job` and the control,
and is then overwritten in `queued.job` and in the journal.
The window covers `wait_for_cleanups` and `clean_up_after_crash` in `Shared::run`.
The current run still uses the new options through its `JobControl`.
The status shows the old ones, and a later run starts from them.
Only copy jobs with a source that is copied into its own directory are affected.

- [x] **2.1** `filemove: keep options that change while a copy gets its names`

  Move the merge into a method that a test can call without threads,
  such as `QueuedJob::take_names(&mut self, named: &TransferJob) -> Arc<TransferJob>`.
  It copies only `sources` from `named` into the current `self.job` with `Arc::make_mut`, and returns the result.
  `settle_names` computes `with_free_names` outside the lock as it does today, since that reads the file system,
  then calls the method under the lock and uses the returned job for the run and for the journal.

  Keep the journal in order with the commands:
  send the `set_job` of the merged job through `write_journal` while the state is still locked,
  then flush the writer after the lock is released, so the names are stored before the first file gets one.
  A failed write still has to reach `RunObserver::show`, with a channel as `JobQueue::submit` uses.

  Tests, written first and failing before the change:

  - A unit test of the method: the queued job got other options after the run took its copy.
    The result has the free names and the other options.
  - A queue test with a journal: submit a copy of a file into its own directory, let it finish,
    and check that the journaled job has the chosen name. This pins the existing behavior.

  The reproducing unit test cannot exist before the method does,
  so write the method with the old behavior first, see the test fail, then change it in the same commit.

### 3. Crash cleanup at the start of a run can delete the staged copy of another job (P3, traced)

`Shared::run` in [queue.rs](../crates/filemove/src/queue.rs) (lines 770 to 771)
calls `clean_up_after_crash` for the interrupted files of a continued job.
`clean_up_after_crash` in [journal.rs](../crates/filemove/src/journal.rs) (lines 362 to 396)
removes every `copy-tmp` entry in the target directory whose name fits an interrupted target,
also in its numbered forms, as long as the interrupted source exists.
It does not ask whether a running transfer owns the entry.
Another job of the same queue, or a `filemove --no-gui` run, can be staging a file with that target name.
A large file that waits for its verification has a closed temporary file, so the delete succeeds on every platform.
The other file then fails to publish and keeps its source.
`cleanup.rs` says that runs wait for cleanups,
which holds for the cleanup threads of stopped and removed jobs and not for the cleanup of a starting run.

- [x] **3.1** `filemove: test that crash cleanup keeps a staged copy in use`

  Reproduce first in the tests of `journal.rs`:
  stage a copy for `to/clip.mkv` with `stage_file_copy` and keep the `StagedCopy`,
  then call `clean_up_after_crash` with an interrupted file whose source exists and whose target is `to/clip.mkv`.
  Today the temporary file is removed. Record that result here.
  Result on macOS: reproduced. The cleanup lists `to/clip.mkv.copy-tmp` as removed while its `StagedCopy` is alive.
  When the delete cannot be reproduced, drop the finding and write the reason into this file instead of fixing.

- [x] **3.2** `filemove: keep staged copies of files that are locked`

  Give `clean_up_after_crash` a second parameter, `is_in_use: &dyn Fn(&Path) -> bool`,
  and skip an entry when it answers true for the target that the entry belongs to.
  A skipped entry is neither removed nor listed in `kept`, and its interrupted file is not counted as moved.
  The target of an entry is its own name without the `copy-tmp` suffix and the counter,
  and the interrupted targets that matched it. Ask for each of them.

  Add `JobLocks::is_locked(&self, path: &Path) -> anyhow::Result<bool>`,
  which compares `normalize_lock_path(path)` with `list_live_locks`.
  It has to count the locks of this process too, so `is_locked_by_other` does not fit:
  two jobs of one queue share one lock owner.
  The locks of the crashed process are dead by their process id, so they do not keep its own leftovers.
  A failing lock database counts as in use.
  Both callers, `Shared::run` and the thread in `Shared::clean_up`, pass a closure over `self.locks`.
  Read the live locks once per cleanup, not once per entry.
  As built, `JobLocks::usage_check` returns that closure and reads the locks at its first call, instead of `is_locked`.
  The cleanup asks only after it listed every directory, so a copy staged before the listing is always covered.

  Tests: the case of 3.1 with a closure that answers true keeps the copy, and with false removes it as before.
  One queue test with a real lock store: a second store handle locks the target, the continued job starts,
  and the staged copy is still there.
  The existing cleanup tests pass `&|_| false`.

  Update the module text of `queue/cleanup.rs` so it says what protects the copies of running jobs.

### 4. The window

Every task here is in `crates/filemove-gui` unless it says otherwise.
The window tests are in `window_tests.rs` and drive a real queue through `Fixture` in `test_helpers.rs`.
New controls get their ids in `control_ids.rs`.
The UI thread never touches the file system, so anything that reads a drive or starts a program runs in the background.
Update `crates/filemove-gui/README.md` in the task that changes keys or adds a way to give the window files.

#### First: what can mislead

- [x] **4.1** `filemove-gui: ask about all files for one question only`

  `AppView::apply_to_all` is one flag for the whole window and is never reset
  (`conflict_panel.rs` lines 33 to 36 and 58 to 62).
  After it is ticked for one job, the next question of any job opens with it ticked,
  and one click on "Replace" then replaces every file of that job whose target exists.

  Keep the flag per job, for example in a map by `JobId`, and drop the entry when the question is answered
  and when the job leaves the list.
  Test first: two jobs that each ask. Tick the box and answer for the first.
  The box of the second is not ticked, and its answer has `apply_to_all` false.

- [x] **4.2** `filemove-gui: show the whole state of a file`

  The State column of the file table is 200 pixels wide and its cells truncate without a tooltip
  (`file_table.rs`, `COLUMNS` and `render_td`), so the reason of a failed or skipped file cannot be read.

  Give every text cell a tooltip with its whole text.
  Add a button next to "Only failed and skipped files" that copies the problem files to the clipboard,
  one line per file with source, state, and reason, read from `JobQueue::problem_files`.
  Test: a job with a failing file. The tooltip text of its state cell is the whole reason,
  and the copied text names the source and the reason.

- [x] **4.3** `filemove-gui: tell files with the same name apart`

  The File column shows only the file name, and the Target column truncates the end of an absolute path.
  Files with one name in different directories look the same.

  Show the source relative to the source of the job that holds it, and the target relative to the target of the job.
  A file that is a source itself keeps its name.
  Put the relative path logic in a function without drawing,
  next to the formatters in `job_row.rs` or in `file_table.rs`,
  with unit tests for a nested file, a file that is a source, and a retried job whose relative target is deep.

  Done in `job_paths.rs`. `JobStatus` names only the first source,
  so `JobQueue::transfer_job` in `crates/filemove` gives the window all of them.

#### Then: what is missing

- [x] **4.4** `filemove-gui: take dropped and pasted files`

  The window takes files only from Explorer through `WindowRequest::Select`.
  Accept files dropped on the window.
  On Windows also accept a paste with Ctrl+V.
  Read it with `cli_tools_filemove::clipboard::ClipboardFiles` on a background thread.
  Both add to `AppView::selection` through `AppView::select`.
  A paste of cut files does not clear the clipboard until the job is submitted as a move.
  The empty list says how to add files instead of only "No transfers".
  Test: a drop event with two paths fills the selection, and the empty list shows the hint.

- [x] **4.5** `filemove-gui: call for attention when a job asks or fails`

  The close button minimizes by default, and a question or a failure then only changes the color of the taskbar button.
  Flash the taskbar button in `taskbar.rs` when a job starts to ask, fails, or finishes with failed files
  while the window is not active. Other systems do nothing, as the progress does today.
  Decide what to flash for from `OverallProgress` or the rows in a function without a window, and unit test that:
  one flash per new question or failure, and none for a state that was already shown.

- [x] **4.6** `filemove-gui: add commands for all jobs`

  The main menu holds only Settings and Quit.
  Add "Pause all", "Continue all", and "Remove finished",
  each as a loop of the existing `JobCommand`s over the rows that allow it.
  "Remove finished" takes finished jobs only, and leaves cancelled and failed ones.
  Test each entry on a fixture with jobs in several states.

- [x] **4.7** `filemove-gui: open the target folder and show a file`

  Add "Open the target folder" to the menu of a row, and "Show in the file manager" for the source
  and the target to a menu of the file table rows.
  Use the helpers of `cli_tools_common::desktop`, called from a background task.
  Go through a seam like `closing::WindowActions`, so tests record the path instead of opening anything.

- [x] **4.8** `filemove-gui: choose verification and conflicts for a job`

  `render_options` in `job_controls.rs` shows verification as a checkbox over three modes:
  a job that compares sizes shows as ticked, and ticking it again changes it to the hash.
  The conflict policy of a job cannot be changed in its row, although `JobCommand::SetOptions` takes it.

  Replace the checkbox with a small menu of the three modes, and add one for the conflict policy,
  with the labels that `settings_window.rs` uses. Share the label tables instead of copying them.
  Give "Unattended" the explanation that the settings window has, as a tooltip.
  Test: choosing "Compare the size" sends that mode, and the shown choice follows the job.

#### Last: smaller points

One commit each, in any order.

- [x] **4.9** `filemove-gui: keep the end of long paths`

  The sources and the target of a row truncate at the end, which cuts the name first.
  Truncate at the start or in the middle instead.
  The minimum window width of 560 pixels leaves about 30 pixels for the paths by the fixed widths in `job_list.rs`.
  Check that with the `snapshot` feature at the minimum size, and raise the minimum or let the numbers shrink.

  Done by truncating at the start and raising the minimum to 720 pixels,
  which the snapshot shows to leave about 200 pixels for the paths.

- [x] **4.10** `filemove-gui: label the time left, and add keys for a row`

  Write the time as "3:12 left" in `JobRow::rate_text`.
  A focused row takes Space for pause and continue, and Delete for removing a job that ended.

- [x] **4.11** `filemove-gui: keep the error line readable`

  The line at the bottom does not truncate, cannot be dismissed, and is cleared by the next command.
  Truncate it with a tooltip, add a button that dismisses it,
  and let a command that succeeds keep the error of an earlier one.

- [x] **4.12** `filemove-gui: ask before removing a job that can continue`

  "Remove from the list" on a cancelled or failed job takes away the way to continue it.
  Ask first when the job has files left, with the alert dialog that quitting uses.

- [x] **4.13** `filemove: tell warnings of a job from its errors`

  `JobStatus::message` holds low space and the dates of folders as well as failures,
  and the row draws all of them in the danger color.
  Add the kind of the message to `JobStatus` in `crates/filemove`, and draw a warning in the warning color.
  This changes a type of the queue protocol, so raise `PROTOCOL_VERSION` in `protocol.rs` in the same commit.

### 5. Full verification

- [ ] **5.1** Run the full checks of `.agents/commands/all-checks.md` on macOS and fix what they find:

  ```shell
  cargo clippy --fix --allow-dirty --workspace
  cargo clippy --fix --allow-dirty --workspace --tests
  cargo fmt
  cargo clippy --workspace --all-targets -- -Dwarnings
  cargo test --workspace
  ./mutants.sh --diff
  ```

  Run the filemove tests on Windows as well before the work counts as done,
  since tasks 2 and 3 change code that the Windows tests cover and task 1 has Windows branches.
  `clippy --fix` on one platform can strip imports that only the other one uses, so check the diff after it.

  The window has Windows only parts, the taskbar button and the clipboard, so tasks 4.4 and 4.5 are checked on Windows.
  Check the layout once with the `snapshot` feature as `crates/filemove-gui/AGENTS.md` describes,
  and run `cargo clippy -p cli-tools-filemove-gui --features snapshot --all-targets -- -Dwarnings`.

  Everything for macOS is done: the commands above, the layout at the smallest window size, and the snapshot lints.
  `cargo clippy` for the Windows target passes too, but nothing has run on Windows.
  Still to do there are the filemove tests, pasting files (4.4), and the flashing taskbar button (4.5).

## Order of work

Task 1 first, since it is the only normal defect and needs macOS.
Tasks 2 and 3 are independent of it and of each other. Both touch `Shared::run`, so do them one after the other.
Task 4 is independent of tasks 1 to 3. Inside it, 4.1 to 4.3 come first, then 4.4 to 4.8, then the rest.
Task 4.13 is the only window task that changes `crates/filemove`.

## Decisions

Both were checked against `crates/db/src/locks.rs` and `queue/cleanup.rs` on 2027-01-02.

- **Keep-both names stay without a lock of their own.**
  A file that gets a numbered name because its target exists holds the lock on its planned target while it is transferred.
  Task 3.2 asks about every interrupted target that an entry fits,
  so a staged `clip (2).mkv` is seen as in use through the lock on `clip.mkv`.
  Only a duplicate inside one job is open, since its planned target belongs to the first file.
  It then takes a second job that continues after a crash with the same name in the same directory at the same moment,
  and the result is one failed file that keeps its source.
  Locking the chosen name costs one committed transaction and one heartbeat thread per file,
  which is what the batches exist to avoid.
  If the case ever shows up, lock the chosen name for duplicates only,
  with a second guard carried through `Destination` and `StagedFile` and checked in `check_held`.
- **The cleanup asks the locks, and is not serialized.**
  `PendingCleanup` only delays runs that are about to start, through `wait_for_cleanups`.
  It does nothing about a job that already runs, which is the case of the finding.
  Making the continued job wait for every running job on its drives would give up parallel jobs after a crash.
  Cleaning up everything when the queue starts would lose the cleanup of a share that is offline then,
  and neither covers a `--no-gui` run in another process.
  Task 3.2 stands as written.

## Open decisions

- **Taking back a quit.**
  After "Finish and quit" the window offers only "Quit now", since `JobQueue::stop` cannot be undone.
  A way back needs a queue that can start jobs again after a drain. It is not planned here.

## Out of scope

- `crates/filemove-shell`, which no review covered.
- Seeing the window run. Task 4 is based on its code, and 4.9 names the one claim that needs a look.
- `drives.rs`, `explorer.rs`, and `test_support.rs` of filemove, which the review did not read.
- The files that a drained batch leaves as started in the journal. They cost a directory scan at the next start
  and change nothing.

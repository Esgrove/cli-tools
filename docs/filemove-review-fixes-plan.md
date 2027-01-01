# filemove review fixes plan

A plan for fixing the three findings of the `filemove` code review made on 2027-01-02 at commit `1e5e54c0`.
The review read the non-test code of `crates/filemove` and the parts of `common` that it uses.
It ran no tests, so every finding is traced and none is reproduced.
The work is meant to run on macOS, since the first finding only shows on Unix.

## Goal

- Each finding is reproduced by a test that fails before its fix, or dropped with the reason written down.
- No fix changes behavior outside its finding.
- No source file is ever removed or replaced by a fix. All three findings leave the sources alone today.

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

- [ ] **1.1** `filemove: test copying symbolic links with hash verification`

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

- [ ] **1.2** `filemove: hash only sources that are verified`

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

- [ ] **2.1** `filemove: keep options that change while a copy gets its names`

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

- [ ] **3.1** `filemove: test that crash cleanup keeps a staged copy in use`

  Reproduce first in the tests of `journal.rs`:
  stage a copy for `to/clip.mkv` with `stage_file_copy` and keep the `StagedCopy`,
  then call `clean_up_after_crash` with an interrupted file whose source exists and whose target is `to/clip.mkv`.
  Today the temporary file is removed. Record that result here.
  When the delete cannot be reproduced, drop the finding and write the reason into this file instead of fixing.

- [ ] **3.2** `filemove: keep staged copies of files that are locked`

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

  Tests: the case of 3.1 with a closure that answers true keeps the copy, and with false removes it as before.
  One queue test with a real lock store: a second store handle locks the target, the continued job starts,
  and the staged copy is still there.
  The existing cleanup tests pass `&|_| false`.

  Update the module text of `queue/cleanup.rs` so it says what protects the copies of running jobs.

### 4. Full verification

- [ ] **4.1** Run the full checks of `.agents/commands/all-checks.md` on macOS and fix what they find:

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

## Order of work

Task 1 first, since it is the only normal defect and needs macOS.
Tasks 2 and 3 are independent of it and of each other. Both touch `Shared::run`, so do them one after the other.

## Open decisions

- **Keep-both names are not locked.**
  `JobLocks::acquire` locks the planned target, and a duplicate gets its numbered name later without a lock.
  Task 3.2 therefore cannot see a staged copy of `clip (2).mkv` as in use through the lock of that name.
  It is covered only when the entry also fits an interrupted target that is locked.
  Locking the chosen name in `keep_both` would close this. It is left out here because it changes the lock protocol.
- **Serializing instead of asking the locks.**
  Task 3 could instead make the cleanup of a starting run exclusive with every other run on the same drives,
  as `PendingCleanup` does for the cleanup threads.
  That would not cover a `--no-gui` run in another process, so the lock check is preferred.

## Out of scope

- `crates/filemove-gui` and `crates/filemove-shell`, which the review did not cover.
- `drives.rs`, `explorer.rs`, and `test_support.rs` of filemove, which the review did not read.
- The files that a drained batch leaves as started in the journal. They cost a directory scan at the next start
  and change nothing.

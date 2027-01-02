# filefind review fixes plan

A plan for fixing the findings of the filefind code review made on 2027-01-02 at commit `1e5e54c0`.
The review covered the five filefind crates, `filefind-common`, `filefind-cli`, `filefind-daemon`, `filefind-tray`,
and `filefind-web`, and the parts of `common` and `db` that they use.
Nine read-only reviewers read the code, and the cited code of every P1 and P2 finding was read a second time.
The review ran no build and no test, so every finding is traced and none is reproduced.
The work is meant to run on Windows, since most findings are in Windows code paths.

## Goal

- Each finding is reproduced by a test that fails before its fix, or dropped with the reason written down in this file.
- No fix changes behavior outside its finding.
- No fix removes, replaces, or moves a user file that stays in place today.
- The three P1 findings are fixed first, since one loses files and two keep the daemon rescanning.

## How to read the tasks

- File and line references are from commit `1e5e54c0`. Find the function by name when the lines have moved.
- Each numbered task is one commit that holds the reproducing tests and the fix, unless it says otherwise.
  The text in backticks after a task number is its commit summary,
  and every commit gets a short body saying what was wrong and what changed.
- The priorities are those of the review: P1 for a high impact defect, P2 for a normal defect,
  and P3 for a low impact one.
- "Traced" means the code was read from the trigger to the failure, and nothing was run.
  "Reviewer traced" means one reviewer traced it and the second reading did not cover it,
  so the reproducing test is also the confirmation.
  "Hypothesis" means a step of the trace depends on behavior of Windows or of a dependency that nobody ran.
- "Latent" means no caller reaches the defect today.

## Rules for every task

- Read the root `AGENTS.md` and the `AGENTS.md` of every crate the task touches before changing it.
- Write the reproducing test first, run it, and see it fail for the reason the finding gives.
  Then fix, and see it pass.
  When the test cannot be made to fail, the finding is wrong.
  Write the reason under the task in this file, tick it, and commit only that.
- Check that every expected value is the correct result, not only what the fixed code prints.
- Tests follow `AGENTS.md`: root-level `#[cfg(test)]` modules without nesting, `TempTree` for trees,
  `IndexFixture` for an index, `isolated_command` for binary runs, and no output on the terminal.
  Tests of Windows behavior carry `#[cfg(windows)]` and tests of Unix behavior `#[cfg(unix)]`.
- After each task run the scoped checks, with the package of the task in place of `filefind-common`:

  ```shell
  cargo clippy --workspace --all-targets -- -Dwarnings
  cargo nextest run --workspace -E 'package(filefind-common)'
  slb crates/filefind-common docs/filefind-review-fixes-plan.md
  cargo run --bin rsorder -- crates/filefind-common
  ```

- A task that changes `filefind-common` also runs the tests of its dependents:

  ```shell
  cargo nextest run --workspace -E 'package(/^filefind-/) | package(cli-tools-dupefind)'
  cargo check -p filefind-common --no-default-features
  ```

- A task that changes `common` or `db` runs `cargo nextest run --workspace`,
  since every tool depends on them.
- A task that changes the TypeScript or CSS sources under `crates/filefind-web/web/` runs the Bun checks
  and commits the rebuilt `assets/app.js` and `assets/app.css` with the sources:

  ```shell
  bun run --cwd crates/web format
  bun run --cwd crates/web verify
  bun run --cwd crates/web build
  ```

- Run the pre-commit hooks with `prek` for each commit.
- Stage with explicit paths, follow `.agents/rules/commit-messages.md`, and do not amend or push.
- Keep the code guidelines from the start: `//!` documentation on new files, docstrings on new items,
  the item order that `rsorder` checks, narrow visibility, named structs instead of tuples,
  no plain `unwrap` outside tests, and comments that describe the current state.
- A task that adds a module, changes a public API, or moves code ends with a guideline pass over the changed files,
  as `.agents/commands/guidelines-review.md` describes.
- Update the `AGENTS.md` of the crate, the `README.md` usage output,
  and the example `filefind.toml` in the commit that changes what they describe.
- Tick the task in this file in the commit that finishes it.

## Tasks

### 1. Files lost by a web move with overwrite

#### 1.1 Same-named sources in one batch replace each other (P1, traced)

`move_indexed_paths` in [actions.rs](../crates/filefind-web/src/actions.rs) (lines 256 to 285)
calls `move_single_indexed_path` (lines 324 to 375) for each source.
Every source gets the target `destination_root.join(file_name)`,
and nothing compares it with the targets of the sources before it.
With `overwrite` set, `safe_move_file` replaces the file that the batch itself moved a moment earlier.
The report counts every source as succeeded, and the replaced files are gone without a copy in the trash.

The trigger is the duplicate view of the dashboard.
It lists files with the same name, so selecting all of them and moving them with "Overwrite" ticked is the normal use.
A source that is already in the destination returns `MoveResult::Unchanged`,
and a later source with the same name replaces it in the same way.

- [x] **1.1** `filefind-web: keep same-named sources of a move from replacing each other`

  Tests, next to the move tests in `actions.rs` or in `tests/server_tests.rs`, each with `overwrite` set:

  - Two indexed files `a/notes.txt` and `b/notes.txt` with different contents, moved to `dest`.
    The first is moved, the second is reported as failed with a message that names the collision,
    and `b/notes.txt` still exists with its contents.
  - The same with the names `Notes.txt` and `notes.txt`, which collide on Windows and macOS.
  - A source that is already in `dest` followed by a source of the same name from another directory.
    The file in `dest` keeps its contents and the second source stays where it is.
  - One source whose name exists in `dest` before the batch. It still replaces that file, as the checkbox promises.

  Fix: reserve each target in a `cli_tools_common::TargetReservations` that lives for the batch,
  before the locks are taken, and fail a source whose target is already reserved.
  Reserve the target of an `Unchanged` source as well.
  The CLI mover follows the same rule, where the first of two equal names wins.

### 2. Recovery scans that never end

The main loop in [daemon.rs](../crates/filefind-daemon/src/daemon.rs) (lines 431 to 466)
answers every live failure with `rescan_and_restart_usn(true)` (lines 569 to 625).
That sets `force_clean_scan`, so every configured root is scanned,
every reachable volume is deleted and inserted again, and the secondary indexes are dropped and rebuilt.
While `recovery_pending` is set or a drive is in `failed_usn_drives`,
the same scan repeats every `scan_interval_seconds.clamp(5, 60)` seconds.
The branch does not look at `is_paused`.
A failure that no scan can clear therefore keeps the daemon rescanning until it is restarted.
Tasks 2.1 to 2.5 each remove one such failure, and 2.6 bounds what is left.

Extract the choice of the next scan from the loop into a small type that takes the time as an argument,
so that the tests below run without a daemon and without sleeping.
That extraction is part of 2.1.

#### 2.1 An unplugged drive (P1, traced, hypothesis for the failing read)

`process_changes` (lines 757 to 802) puts a drive whose journal read fails into `failed_usn_drives`.
`rescan_and_restart_usn` then fails to start the monitor of the missing drive,
puts the old monitor back, sets `recovery_pending`, and returns an error (lines 582 to 623).
Every retry does the same.
The one unverified step is that a journal read fails once the volume is gone.

- [x] **2.1** `filefind-daemon: stop recovering a drive that is gone`

  Tests: a monitor whose drive is no longer among the mounted volumes is dropped,
  the drive leaves `failed_usn_drives`, `recovery_pending` stays clear, and no scan is requested for it.
  When the drive is back, its monitor starts again from the stored bookmark.
  A drive that is still mounted and fails keeps its recovery scan.

  Fix: before a failed drive counts for recovery, ask whether its volume is mounted.
  Drop the monitor of an absent drive and start it again when the volume is back,
  on the same check that brings unavailable roots back.

#### 2.2 A monitored drive without a volume row (P2, traced)

`start_monitors` (lines 638 to 651) starts a monitor for every drive that `configured_drives_for_paths` returns,
also when every configured path on the drive is inaccessible and the drive has no volume row,
as with a mistyped directory.
The monitor starts at USN 0.
The first delete record fails in `delete_by_reference` (lines 1061 to 1068), the drive counts as failed,
and a clean rescan runs at once with no interval.
The rescan cannot create the volume, the monitor starts at 0 again, and the next tick repeats it.

- [x] **2.2** `filefind-daemon: follow the journal only of a drive that is indexed`

  Tests: with `paths` holding a missing directory on a present drive, no monitor starts for that drive,
  and a delete record for a drive without a volume row requests no scan.
  Once a scan has created the volume row, the monitor starts from the bookmark of that scan.

  Fix: start a monitor only for a drive that has a volume row, at startup and after a scan.
  `delete_by_reference` keeps returning false for a missing volume,
  which `failed_usn_batch_on_one_drive_does_not_block_healthy_drive_checkpoint` expects.

#### 2.3 One unreadable directory of an incoming tree (P2, traced)

`index_directory_descendants` (lines 1361 to 1376) returns false when one `read_dir` below a created
or renamed directory fails.
The drive then counts as failed, or the watcher sets `recovery_pending`, and everything is scanned clean.
A directory that is removed between its listing and its read does this, as temporary and build trees do all day.
The scanner skips such a directory with a warning, so the recovery scan ends in the state the walk was already in.

- [x] **2.3** `filefind-daemon: skip an unreadable directory of an incoming tree`

  Tests: an incoming tree with one subdirectory that is gone when it is read, and on Unix one that denies access.
  The readable entries are indexed, the handler reports success, and no scan is requested.
  An unreadable root of the incoming tree still counts as handled, since the next record or scan covers it.

  Fix: log the warning and go on, as `filefind_common::walk` does for an unreadable subdirectory.

#### 2.4 A watch that fails at once (P2, reviewer traced)

A configured root whose `watch()` returns an error stays unregistered in
[watcher.rs](../crates/filefind-daemon/src/watcher.rs) (lines 319 to 386).
`has_unregistered_paths` then stays true,
so `needs_unavailable_retry` runs an incremental scan of every root at the short retry interval,
and the watch fails again each time.
`dead_watches.rs` already guards the watch that is accepted and ends at once. This is the same case one step earlier.

- [x] **2.4** `filefind-daemon: retry a refused watch at the scan interval`

  Tests: a root that exists and whose watch is refused does not turn on the short retry interval.
  It is tried again by the next periodic or requested scan.
  A root that does not exist keeps the short interval, which `unix_daemon_lifecycle_tests.rs` expects.
  Inject the failing watch through the seam the watcher tests already use, or add one.

  Fix: record a refused watch with the dead watches, so that it is registered again by the next scan
  and does not count as unregistered.

#### 2.5 An unreadable directory that repeats under subtree coverage (P2, reviewer traced)

When a drive is scanned with `ScanCoverage::Subtrees`, the scan does not advance the USN bookmark
([scanner.rs](../crates/filefind-daemon/src/scanner.rs), lines 1214 to 1227).
A record that fails is then read again after every recovery scan.
Task 2.3 removes the known record of this kind. This task confirms that no other record can repeat.

- [x] **2.5** `filefind-daemon: test that a failed record is not replayed forever`

  Test: a drive with subtree coverage and a record that fails once.
  After one recovery scan the monitor continues past the record.
  When the test passes after 2.3 without another change, commit it as a regression test and say so in the body.
  Otherwise advance the in-memory cursor of the restarted monitor past a record that a scan has covered.

#### 2.6 The retry itself (P1, traced)

- [x] **2.6** `filefind-daemon: scan once for a failure and back off after that`

  Tests, on the type extracted in 2.1:

  - A live failure requests one scan at once.
  - A second failure of the same drive before a successful poll waits, and each further one waits twice as long,
    up to `scan_interval_seconds`.
  - A successful poll of the drive resets the wait.
  - While the daemon is paused, no recovery scan starts, and the pending one starts on resume.
  - The scan for a failed drive is incremental.
    It is clean only when the database was empty or the config asks for it.

  Fix: keep the failure count and the next allowed time per drive, and gate the recovery branch on `is_paused`.
  Use an incremental scan for recovery.
  An incremental scan already replaces every entry of a volume whose journal cannot cover the gap,
  and removes stale paths by file reference otherwise, so a clean scan adds only the cost.
  The incremental scan is decided, see "Decisions".

#### 2.7 Every root is scanned while one is offline (P3, by design)

While a configured root is inaccessible, `unavailable_roots_pending` stays set (lines 444 to 448 and 615 to 619),
and the loop runs `rescan_and_restart_usn(false)` at the short retry interval (lines 458 to 466).
Each retry scans every accessible root again, every 60 seconds or less, for as long as a share or a drive is away.
The review did not count this as a defect, since the retry is what brings a root back.
Scanning only the root that came back is decided, see "Decisions".

- [x] **2.7** `filefind-daemon: scan only the root that came back`

  Two commits. The first one adds the scan of chosen roots to the scanner,
  with the summary `filefind-daemon: scan a chosen set of the configured roots`.
  Tests:

  - A scan of one of two configured roots on the same drive writes the entries of that root,
    keeps the entries of the other root, also those whose files are gone,
    and leaves the USN bookmark and the `last_scan_time` of the volume as they were.
  - A scan of a root that is the only configured path of its volume reconciles the volume as a full scan does.
  - A chosen root that is not among the configured roots is an error.
  - On the type extracted in 2.1: while a root stays inaccessible, no scan is requested.
    When it is accessible again, one scan of that root is requested, and its watch is registered.
  - A root whose watch is not registered yet gets the same scan of that root alone.
  - `unavailable_root_does_not_stall_live_updates_on_healthy_root_and_recovers_when_restored`
    in `unix_daemon_lifecycle_tests.rs` keeps its result.

  Fix: the daemon keeps the roots of `ConfiguredScanOutcome::inaccessible_paths` in place of the flag.
  At the retry interval it only checks whether each of them is accessible,
  with the check that `categorize_paths` uses.
  A root that is back is scanned through a scanner entry that takes the roots to scan.
  That entry gives a root `ScanCoverage::Subtrees` whenever its volume has configured roots outside the chosen set,
  so that it neither reconciles the rest of the volume nor moves the bookmark.
  Start the USN monitor or the watch of the root after its scan, as the full scan does.
  This task builds on 2.4, which takes the refused watch out of the retry.

### 3. Volumes stored by serial and looked up by drive letter

`upsert_volume` in [database.rs](../crates/filefind-common/src/database.rs) (lines 239 to 271) keys a volume by its serial.
Nothing retires another row with the same mount point, so two rows can share one:

- An indexed NTFS drive is formatted, or two removable NTFS disks take turns on one letter.
  `mft.rs` (lines 298 to 307) stores the real serial with the mount point "E:".
- A drive is walked once without administrator rights, which stores the serial `path:E:\`,
  and is later scanned through the MFT with its real serial.

Everything that follows changes resolves the volume by drive letter or by path:

- `get_volume_last_usn` (lines 1187 to 1201) returns the bookmark of the first row at the mount point in id order.
- `update_volume_usn_by_drive` in [write_scope.rs](../crates/filefind-common/src/database/write_scope.rs)
  (lines 414 to 444) writes the bookmark to every row at the mount point.
- `find_most_specific_volume` in [scope.rs](../crates/filefind-common/src/scope.rs) (lines 624 to 629)
  breaks a tie by the lowest volume id.
- The scan stores its bookmark by the id of the current serial
  ([scanner.rs](../crates/filefind-daemon/src/scanner.rs), lines 1203 to 1207 and 1273 to 1277).

After a format or a swap the monitor starts from the bookmark of the old disk,
fails the range check in `journal_position_invalid`, and requests a clean rescan on every tick.
The loop survives a restart and ends only with `filefindd remove` of the old volume.
With a walk volume and an MFT volume on one drive, a created file is stored under the most specific volume,
while journal deletes and renames look in the volume of the drive,
so deleted files stay indexed and renamed files leave a second row.
Two reviewers reported this independently, and no test has two volumes at one mount point.

- [x] **3.1** `filefind-common: read and write the journal bookmark of one volume`

  Tests in `database.rs` with two volumes at "E:", one of them with the mount point spelled `E:\`:

  - The bookmark read for the volume of the mounted serial returns its own value, whichever row has the lower id.
  - A bookmark update changes only that row and leaves the `last_usn` and `last_scan_time` of the other.
  - `get_volume_last_usn` and `update_volume_usn_by_drive` with one volume per letter behave as they do today.

  Fix: add the read and the update by volume id, and keep the by-drive forms for the callers that have one volume.
  `IndexWriteBatch` gets the update by id as well, with its delta.

- [x] **3.2** `filefind-common: retire the volume that a mount point held before`

  Tests:

  - A new serial at the mount point of an online volume marks the old volume offline.
    Its rows stay, as the entries of a disconnected drive do.
  - A volume with a real serial at a drive root replaces a `path:` volume of the same drive.
    The walk volume and the rows it still owns are removed in the same transaction,
    and the rows that the scan has written belong to the new volume.
  - A `path:` volume of a subdirectory, such as `D:\Data`, is replaced the same way
    when the drive is scanned through the MFT, and stays when the drive is only walked.
  - `find_most_specific_volume` prefers an online volume on a tie.
  - A network share with a `path:` serial is not touched by a volume on another mount point.

  Fix: do the retirement in `upsert_volume`, in its write transaction, and advance `index_revision` once.
  `find_most_specific_volume` takes the online state into account, so `VolumeMount` carries it.
  No stored type changes, so the schema version stays.
  A database that already holds such rows is repaired by the next scan of the drive. Test that as a case of its own.

- [x] **3.3** `filefind-daemon: follow the journal of the mounted volume`

  Tests in `daemon.rs`, with records replayed as the existing journal tests do:

  - Two volume rows at "D:". The monitor starts from the bookmark of the mounted serial,
    and a poll stores the new bookmark on that row only.
  - A walk volume at `D:\Data` next to the drive volume "D:", as an index from before 3.2 holds them.
    A create, a delete, and a rename of one file under `D:\Data` leave no row behind.

  Fix: `start_usn_monitor` reads the serial of the mounted volume,
  resolves its row, and keeps the volume id in `VolumeMonitor`.
  The bookmark is read and written by that id.
  `delete_by_reference`, `update_renamed_file`, and the create and modify handlers use the same volume id for a drive,
  instead of resolving "D:" in one place and the full path in another.
  Key the directory path cache by volume id where it is keyed by drive letter today,
  or clear the entries of a drive when its serial changes.

### 4. The watcher

#### 4.1 A modified path on a volume that is gone (P2, traced, hypothesis for the error code)

`handle_modified_event` in [daemon.rs](../crates/filefind-daemon/src/daemon.rs) (lines 1257 to 1283)
treats a `NotFound` from `fs::metadata` as a delete.
`handle_deleted_event` (lines 1724 to 1742) protects only the watched root itself,
so a directory below it loses its whole subtree in the index when the share or the drive goes away
while a `Modified` event is pending.
The pruner already refuses this case with `mount_root_is_available`.
The same unguarded probes are in `watcher/pending_events.rs` (lines 129 to 133 and 280 to 282).
Which error Windows returns at the moment of the disconnect was not run.

- [x] **4.1** `filefind-daemon: keep the entries of a path whose volume is gone`

  Tests with a `TempTree` root that is watched and indexed:

  - The root directory is removed and a `Modified` event for an indexed directory below it is handled.
    The entries stay and a scan is requested.
  - The root exists and the directory below it is gone. The subtree is removed, as today.
  - The same two cases for a pending rename half and a pending create in `pending_events.rs`.

  Fix: before a missing path counts as deleted, check that the root of its watch and the root of its mount are there,
  with `cli_tools_common::mount_root_is_available`, as `pruner.rs` does.
  Otherwise keep the entries and request a scan.

#### 4.2 The notify thread blocks on a full channel (P2, traced)

`NotifyHandler::handle_event` in [watcher.rs](../crates/filefind-daemon/src/watcher.rs) (line 495)
calls `blocking_send` on a channel of 1000 events, and the debounced events go through a second channel of 1000.
While the daemon scans or is paused it does not drain them.
With both full, the thread of `notify` is parked in the callback.
`watch()` of `notify` 9.0.1 on Windows waits for an answer from that thread,
so `ensure_watches` for a root that came back never returns and the main loop stops for good.
`AGENTS.md` forbids the callback to take a lock that is held during a call into `notify`.
A bounded blocking send is the same dependency through a channel.

- [x] **4.2** `filefind-daemon: never block the notify thread on a full channel`

  Tests: with a channel of capacity one that nobody drains, the handler returns for every event,
  and `rescan_needed` is set once an event was dropped.
  With room in the channel, every event arrives and no scan is requested.
  Make the capacity a parameter of the constructor the tests use.

  Fix: `try_send` in the callback, and a requested scan when the channel is full.
  Add the rule to the watcher section of `crates/filefind-daemon/AGENTS.md`.

#### 4.3 A swap inside one debounce window (P3, traced)

`PendingEvents` in [pending_events.rs](../crates/filefind-daemon/src/watcher/pending_events.rs) (lines 218 to 267)
collapses `a` to `tmp` and `tmp` to `b` into `a` to `b` and keeps the sequence number of the first rename.
With `b` to `a` between the two, as `BatchRenamer` renames a swap, the collapsed rename is emitted first.
The handler then removes the entry of `b` that it has just written, and the index ends with `a` alone.

- [x] **4.3** `filefind-daemon: order a collapsed rename after the renames it follows`

  Tests in the root-level test modules of `pending_events.rs`:

  - `a` to `tmp`, `b` to `a`, `tmp` to `b` is emitted in an order that leaves both `a` and `b` indexed.
    Apply the emitted changes to an index in the test, so the expected value is the final state and not an order.
  - The rotation `a` to `tmp`, `b` to `b.old`, `tmp` to `b`.
  - The chain cases that the current tests cover keep their results.
    Read what case 4 (lines 723 to 735) protects before changing the rule it encodes.

  Fix: a collapsed chain takes the sequence number of its last rename
  when another pending change touches its source or its destination.

#### 4.4 Events buffered during the startup scan (P3, reviewer traced)

`start_monitors` in [daemon.rs](../crates/filefind-daemon/src/daemon.rs) (lines 656 to 670) replaces the watcher
when a USN monitor could not start, and drops the receiver of the old one without draining it.
The events that were buffered during the startup scan are lost, and no scan follows.

- [x] **4.4** `filefind-daemon: scan again when a replaced watcher held events`

  Test: a watcher with buffered events is replaced, and the daemon requests a scan of the watched roots.
  Fix: request the scan on the new watcher whenever the old one is replaced after the startup scan.

#### 4.5 The monitored volume count (P3, traced, two reviewers)

`update_monitored_volumes_count` (lines 717 to 724) stores the USN monitors plus the live watches.
Four places in [ipc_server.rs](../crates/filefind-daemon/src/ipc_server.rs) (lines 239, 253, 284, and 349)
overwrite the same value with the number of volumes in the index on every publish.

- [x] **4.5** `filefind-daemon: report the monitors in the status, not the indexed volumes`

  Test: publishing a snapshot, a delta, and a reload leave `monitored_volumes` as the daemon set it.
  Fix: remove the four stores.
  Check that `unix_daemon_lifecycle_tests.rs` (line 544) still waits for the watch it means to wait for.

### 5. NTFS reading and the scanner

#### 5.1 No file times from an MFT scan (P2, traced)

`resolve_entries` in [mft.rs](../crates/filefind-daemon/src/mft.rs) (lines 446 to 457) stores `created_time`
and `modified_time` as `None`.
`get_file_size` (lines 611 to 632) gets both times from `GetFileAttributesExW` and returns only the size.
The web filter in `memory_index/web_search.rs` (lines 377 to 392) drops an entry without a modified time
whenever a date filter is set, so the filter finds nothing on a drive that is scanned through the MFT.
Every rescan also replaces the times that a live change stored.

- [x] **5.1** `filefind-daemon: store the file times of an MFT scan`

  Two commits. The first one changes the shared reader,
  with the summary `filefind-common: read the file times with the sizes`.
  Tests:

  - `fill_file_sizes` in `walk.rs` with a fake reader fills the size and both times of each file and skips directories.
  - On Windows, `get_file_size` on a `TempTree` file returns its size and a modified time that equals `fs::metadata`.
  - An MFT entry list resolved with a fake reader carries the times into the `FileEntry` values.

  Fix: the reader returns a small named struct with the size and the two times, and `fill_file_sizes` stores all three.
  Keep `benches/walk.rs` compiling and rename the function when its name no longer fits.

#### 5.2 Size 0 for long paths (P2, traced, hypothesis for the path limit)

`get_file_size` passes the plain path to `GetFileAttributesExW`.
The daemon has no manifest that makes it long path aware, so a path of 260 characters or more fails and gives size 0.
Live changes use `std::fs::metadata`, which handles long paths, and the next rescan sets the size back to 0.

- [x] **5.2** `filefind-daemon: read the size of a file with a long path`

  Test on Windows: a `TempTree` file whose full path is longer than 260 characters has its real size and times.
  Fix: give the call the verbatim form of the path.
  Use the helper of `cli_tools_common::paths` for it, or add one there, since the web actions need the same.

#### 5.3 A root behind a junction or a short name (P2, reviewer traced)

A configured directory that is a junction, a symbolic link, a mount point,
or written with an 8.3 name classifies as a local directory in
[scanner.rs](../crates/filefind-daemon/src/scanner.rs) (lines 642 to 662).
The MFT filter in `mft.rs` (lines 436 to 444 and 856 to 863) compares text against paths
that are resolved through parent references, so nothing below the root matches.
The scan reports success with no entries and there is no fallback to a walk.

- [x] **5.3** `filefind-daemon: walk a root that the MFT does not list under its own path`

  Tests of the path classification with an injected resolver:
  a root whose resolved path differs from its own is classified for the walk,
  and a plain directory keeps the MFT scan.
  On Windows, one test with a real junction from `TempTree`, skipped when the junction cannot be created.
  Fix: resolve each local directory root once, and walk and watch it when the result differs.

#### 5.4 Smaller items

- [x] **5.4** `filefind-daemon: close the volume handle when the journal query fails` (P3, traced)

  `UsnMonitor::new` in [usn.rs](../crates/filefind-daemon/src/usn.rs) (lines 194 to 209) returns early
  after `CreateFileW` when the journal query fails, before the handle has an owner.
  One handle leaks per scan of a volume without an active journal.
  Fix: wrap the handle in its owning type directly after it is opened.
  No volume without a journal is available to a test, so this task has no reproducing test.
  Say so in the commit body.

- [x] **5.5** `filefind-daemon: hand a scan to the running daemon` (P3, reviewer traced)

  `filefindd scan` (`main.rs`, line 181) scans next to a running daemon.
  Its snapshot can put back a name the daemon has already renamed and move the bookmark backwards,
  and the daemon never reads those records again.
  Test: with a `PipeDaemon` as the running daemon, `filefindd scan` sends the rescan request
  and writes nothing to the index.
  Fix: check for a running daemon as `reset` does, and send it the rescan request.

- [x] **5.6** `filefind-daemon: apply the exclude rules before the size reads` (P3, traced)

  `resolve_entries` (`mft.rs`, lines 417 to 463) reads a size for every file,
  and `filter_included_entries` drops the excluded ones afterwards, although the doc comment (line 242)
  says a dropped entry costs no read.
  Test: with a counting reader and an excluded directory, no read happens below that directory.
  Fix: pass the scope into `resolve_entries`.

- [x] **5.7** `filefind-daemon: check the journal that a stored bookmark belongs to` (P3, hypothesis)

  Only `last_usn` is stored, so a journal that was deleted and created again
  while the daemon was down is noticed only when the bookmark is outside the range of the new one.
  First find out from the Windows documentation and a test on a scratch volume, if one is at hand,
  whether a read from a USN that is not at a record start fails.
  When it fails, the existing fallback covers the case. Write that here and tick the task.
  Otherwise store the journal id next to the bookmark, bump `INDEX_SCHEMA_VERSION` with a migration step,
  and replace the entries of the volume when the id differs.

  Result: no change is needed.
  The documentation of `READ_USN_JOURNAL_DATA` does not say what happens between records,
  so the unprivileged read `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` was tried on the system drive of Windows 11.
  It accepted all of 300 record starts.
  Of the 4566 positions between records in 40 000 bytes of the journal it refused 4558 with `ERROR_INVALID_PARAMETER`,
  and accepted only the unused ends of 4096 byte pages.
  The same check is assumed for `FSCTL_READ_USN_JOURNAL`, which needs administrator rights and was not tried.
  A bookmark of a deleted journal therefore fails its first read unless it is also a valid position of the new one,
  which fewer than one in ten of the multiples of eight in the measured range are.
  That also takes a new journal that has already grown past the bookmark while the daemon was down,
  so the journal id is not stored.

### 6. Changes from other tools

#### 6.1 A root outside the configured paths counts as covered (P2, traced)

`read_index_files_with_config` in [index_read.rs](../crates/filefind-common/src/index_read.rs) (lines 99 to 105)
takes a root as covered when its volume is online and the root is not excluded.
With `paths = ["C:\\Media"]` the volume is "C:", so `C:\Downloads` counts as covered and returns no files.
`dupefind --index` walks only the uncovered roots and treats the directory as empty.

- [x] **6.1** `filefind-common: walk a root that is outside the configured paths`

  Tests with a non-empty `config.daemon.paths`, which no test of the file has today:

  - A root on the indexed drive outside every configured path is uncovered.
  - A root above a configured path is uncovered, so the caller walks all of it.
  - A root inside a configured path is covered, as is every root when `paths` is empty.

  Fix: use `scope.is_included` for the check.
  Run the dupefind tests, and add one case to its index source tests.

#### 6.2 A move that is skipped as already applied (P2, traced)

`file_move_already_observed` in [index_updates.rs](../crates/filefind-common/src/index_updates.rs) (lines 844 to 849)
returns true when the destination row has the reference of the file on disk and the source row has another one.
A source row without a reference passes that test.
A file moved from a share to an NTFS drive while the daemon runs is such a case:
the journal has added the destination, the queued move is skipped, and the source row stays until the next prune.
The doc comment says the source path must have been reused by another file, which this branch never checks.

- [x] **6.2** `filefind-common: remove the source of a move that the journal has added`

  Tests: an indexed source without a reference on a walked volume,
  and a destination row with the reference of the file on disk.
  After the drain only the destination row is left, with its reference.
  The test for a reused source path keeps its result.
  Fix: return true on that branch only when the source row has a reference of its own,
  or when another file exists at the source path.

#### 6.3 A directory move that the journal has applied (P3, traced, two reviewers)

`apply` (lines 199 to 226) adds a directory move to `DrainReport::directory_changes`
also when `directory_move_already_observed` found another directory at the old path.
The daemon then rebases the cached paths of that new directory onto the destination (`daemon.rs`, lines 1663 to 1678),
and later records inside it resolve to paths that do not exist.
A removal of a path that exists again is already left out.

- [x] **6.3** `filefind-common: leave a followed directory move out of the drain report`

  Tests: the report of such a move is empty, and a daemon test shows that the cached path of the new directory stays.
  `directory_changes_are_reported_for_path_caches` keeps its result for a move of a directory that is not indexed.
  Fix: give the observed case its own outcome and skip it when the report is built.

#### 6.4 Smaller items

- [x] **6.4** `filefind-common: keep a volume reachable after an error on one path` (P3, hypothesis for the trigger)

  `RemovalProbe` (`index_updates/removal_probe.rs`, lines 44 to 66) marks a whole volume
  as unreachable for the rest of the drain on any error but `NotFound`.
  Test on Unix:
  a removed path whose parent is now a file,
  then a second removal on the same volume that exists again and keeps its entry.
  Fix: count `NotADirectory` as missing, and do not mark the volume on `PermissionDenied`.

- [x] **6.5** `filefind-common: set aside a queued batch that cannot be decoded` (P3, hypothesis)

  A value of the pending table that does not decode panics in `crates/db/src/codec.rs` (line 49)
  for the daemon on every tick, for the CLI, and for `read_default_index_files`, and it blocks every batch behind it.
  Only a newer tool or a damaged file can write such a value.
  Test: a batch with bytes that do not decode, then a valid batch.
  The drain reports a warning for the first, applies the second, and leaves an empty queue.
  Fix: read the queue with a decode that returns an error, and delete a batch that fails with a warning in the report.
  Keep the change inside `filefind-common` when the `db` codec allows it.

- [x] **6.6** `filefind-common: leave the dropped indexes alone while their scan runs` (P3, traced, two reviewers)

  `initialize_schema` (`database/schema.rs`, lines 252 to 276) rebuilds the secondary indexes on every open
  that finds them dropped.
  A tool that queues changes during a clean scan therefore waits for a rebuild of the whole index.
  Tests: an open with the indexes dropped by a live owner rebuilds nothing, and case-insensitive lookups still work.
  An open after the owner died rebuilds them.
  Fix: store the process id of the scan that dropped them, and rebuild only when that process is gone,
  with the liveness check of `cli_tools_db::locks`.

- [x] **6.7** `filefind-common: keep the fixture database whatever FILEFIND_DB says` (P3, traced)

  `IndexFixture::apply_pending_changes` (`test_support.rs`, lines 133 to 141)
  goes through `IndexUpdater::open_with_config`, and `resolve_database_path` prefers a non-empty `FILEFIND_DB`.
  With the variable set in the shell that runs the tests, fixtures drain and write the real index.
  Test: a child run of the test binary with `FILEFIND_DB` pointing at a second temporary database,
  as the `index_read` tests start one. The second database stays untouched.
  Fix: open with `IndexUpdater::open_at`, in `IndexFixture` and in the unit fixtures of `index_updates.rs`
  (lines 1024 to 1046).

### 7. Scope and configuration

#### 7.1 A suffix rule does not cover what is below a match (P2, traced)

`ExcludeMatcher::Suffix` in [scope.rs](../crates/filefind-common/src/scope.rs)
(line 499) matches with `ends_with` on the whole path.
`exclude = ["*.bak"]` excludes the directory `dir.bak` and not `dir.bak\keep.txt`.
MFT scans, journal records, watcher events, and created entries check each path on its own and index the contents,
while the walker never enters the directory.
The doc comment of `is_excluded` promises the check for every ancestor.

- [x] **7.1** `filefind-common: exclude what is below a directory that a suffix rule matches`

  Tests in the scope tests: `*.bak`, `*.photoslibrary`, and `*\node_modules` against a matching directory,
  a file in it, a file two levels down, and a sibling whose name only contains the suffix in the middle.
  The same for Unix paths.
  Fix: match the suffix at the end of the path or directly before a separator.
  Run the daemon tests, since the scanner and the watcher share the rules.

#### 7.2 A config that does not parse is replaced without a word (P2, traced)

`UserConfig::load_from_path` in [config.rs](../crates/filefind-common/src/config.rs) (lines 266 to 273)
falls back to the defaults with a `warn!`.
The CLI and the tools that queue changes install no tracing subscriber, so nothing is printed.
With a custom `database_path`, `filefind` then reads the default database
and the tools stop queuing their changes, both without a message.

- [x] **7.2** `filefind-common: report a config file that cannot be read`

  Tests:

  - `filefind` with a malformed `FILEFIND_CONFIG` exits with an error that names the file and the problem.
  - `enqueue_default` and `read_default_index_files` with such a file return a warning and touch no database.
  - A missing config file still gives the defaults without a message.

  Fix: the CLI loads with `load_strict`, as the daemon does.
  The queue, the drain, and the index read load strictly too and turn the error into one of the warnings they return,
  so the library still prints nothing.
  Check every caller of `UserConfig::load` and keep the fallback only where it is wanted, as in the tray.

#### 7.3 Smaller items

- [x] **7.3** `filefind-common: anchor an absolute exclude rule at the root` (P3, traced)

  A rule such as `/data/cache` or `\\nas\media\skip` becomes a run of components (lines 490 to 493)
  that matches anywhere, so `/backup/data/cache/x` is excluded too,
  and `excluded_paths_below` does not report it.
  Tests: the two rules against a path at the root and one deeper,
  and a rule that is a bare name, which still matches at any depth.
  Fix: a rule that starts with a separator matches only from the start of the path.

- [x] **7.4** `filefind-cli: open the browser only when the config allows it` (P3, traced)

  `[web] open_browser` (`config.rs`, lines 170 to 172) is parsed and never read,
  and it is missing from `filefind.toml` and from the web options in `crates/filefind-common/AGENTS.md`,
  as is `page_size`.
  Test: the launch plan of `filefind web` opens no browser with `open_browser = false`, and `--no-open` still wins.
  Fix: read the option in `web.rs`, and document both options.

### 8. The index database

- [x] **8.1** `filefind-common: fold titlecase letters in the path key` (P3, traced)

  `fold_path_key` (`database/schema.rs`, lines 393 to 399) lowercases only when it sees an uppercase letter.
  A titlecase letter such as "ǅ" is not uppercase and still changes when lowercased,
  so two spellings of one path get different keys.
  Test: a lookup of a path with such a letter, spelled with and without an uppercase letter elsewhere, finds the entry.
  Fix: borrow the string only when lowercasing would change nothing.
  Keys of existing databases were written by the old function,
  so bump `INDEX_SCHEMA_VERSION` with a migration step that rebuilds the folded path index.

- [x] **8.2** `filefind-common: keep both paths of a hard link in the stale path cleanup` (P3, latent)

  `delete_stale_mft_paths` (`database.rs`, lines 959 to 1042) deletes both rows of two entries with one reference
  when the secondary indexes exist, and one of them when they are dropped.
  No scan emits two names for one file today.
  Test: two entries with one reference are both kept, with the indexes present and with them dropped.
  Fix: collect the pairs of reference and path of the entries first,
  and treat a stored path as stale only when it is in none of them.

### 9. The in-memory index and its queries

- [x] **9.1** `filefind-common: lowercase an extension the same way for analytics and filters` (P3, traced)

  `analytics.rs` (lines 195 to 202) keys an extension with non-ASCII letters by its ASCII lowercase form,
  and the filter in `web_search.rs` (lines 226 to 231 and 355 to 357)
  compares an ASCII-lowercased request with the fully lowercased name.
  Test: `a.ÄÖ` and `b.äö` give one extension row, and a filter for either spelling returns both files.
  Fix: use the extension of the lowercased name in both places, and lowercase the request the same way.

- [x] **9.2** `filefind-common: list only directories below a volume as largest` (P3, traced)

  `build_largest_directories` (`analytics.rs`, lines 445 to 450) keeps the mount point of a directory volume
  and the ancestors that the rollup creates above it (`rollup.rs`, lines 438 to 464), each with the whole volume.
  Test: with a volume at `D:\Projects\MyApp`, neither it nor `D:\Projects` is in the list,
  and its subdirectories are.
  Fix: leave out the mount points and every node above one.

- [x] **9.3** `filefind-common: count an inner volume once in the root totals` (P3, traced)

  `list_root_volumes` (`rollup.rs`, lines 252 to 345) adds up the recursive totals of every mount,
  so a volume inside another one counts twice.
  Task 3.2 removes the common way to get such rows. Test the totals with `E:\` and `E:\Photos` anyway.
  Fix: take the total from the outermost mounts.

- [x] **9.4** `filefind-common: find a name that ends in a capital sigma` (P3, traced)

  `ΟΔΟΣ.txt` is lowercased as a whole to `οδοσ.txt`, while the needle `ΟΔΟΣ` becomes `οδος` with a final sigma,
  so a name or glob search misses the file, in the memory index and in `database/search.rs` alike.
  Tests: the searches `ΟΔΟΣ`, `οδος`, and the glob `οδος*` find the file in both backends.
  The duplicate grouping test at `database.rs` (lines 5187 to 5202) keeps its result.
  Fix: fold the final sigma to the plain one in the lowercased names and in the needle.
  The stored lowercase arenas change, so check the benchmarks in `benches/database.rs` for a regression.

- [x] **9.5** `filefind-common: compare a Unix path prefix with its letter case` (P3, traced)

  The `path_prefix` filter (`web_search.rs`, lines 468 to 499) lowercases the prefix
  and compares it with the lowercased path also for Unix paths, which the explorer keeps apart by case.
  Test: with `/r/A/A.txt` and `/r/a/a.txt`, the prefix `/r/A` returns only the first.
  Fix: compare exactly for a Unix path and without case for a Windows one.

- [x] **9.6** `filefind-common: select the same subtree in memory as in the database` (P3, latent)

  `collect_subtree_paths` (`memory_index.rs`, lines 817 to 845)
  ignores the backslash spelling of a prefix written with forward slashes,
  and trims a trailing separator that the database keeps (`write_scope.rs`, lines 1170 to 1216).
  A replayed delta can then keep deleted entries, or remove a whole drive for the prefix `D:\`.
  No daemon caller passes such a prefix.
  Tests: a batch delete and a directory move with `C:/Media/Shows`, and a delete with `D:\`,
  each compared with a fresh load of the database after the commit.
  Fix: share the prefix normalization between the two.

- [x] **9.7** `filefind-common: make the in-memory moves match the database` (P3, traced)

  `update_file_path`, `rebase_files_under_path`, and `reconcile_simultaneous_file_moves` of `MemoryIndex`
  (`memory_index.rs`, lines 398 to 441 and 530 to 570) keep file references the database clears,
  overwrite destinations the database refuses, and collapse paths for a prefix with a trailing separator.
  Only the web source without a database calls them (`filefind-web/src/source.rs`, lines 444 and 449).
  Tests: each operation on a `MemoryIndex` and on a `Database` with the same entries, compared after the change.
  Fix: apply the rules of `write_scope.rs`, and remove `reconcile_simultaneous_file_moves` when nothing calls it.

### 10. The command line tool

#### 10.1 A move to a mapped drive stores a lowercased share (P2, traced)

`resolve_stored_destination_key` in [mover.rs](../crates/filefind-cli/src/mover.rs) (lines 562 to 587)
builds the index key from the key of the mapping table,
which `build_path_mappings` lowercases ([lib.rs](../crates/filefind-common/src/lib.rs), line 506).
With the example mapping `\\192.168.1.106\Home` to "X",
a file moved to `X:\dest` is stored under `\\192.168.1.106\home\dest`.
Subtree updates compare the stored paths exactly, so later renames and deletes of `dest` skip the row.
With `--force`, `reconcile_moved_file` looks the destination up by the exact key
and misses the row in its stored spelling, so the file is indexed twice.

- [x] **10.1** `filefind-cli: keep the stored spelling of a mapped destination`

  Tests in the mover tests, with a share stored as `\\NAS\Share`, which no test uses today:

  - A move to the mapped drive stores the row below `\\NAS\Share` in the spelling of the other rows.
  - With `--force` and an indexed file at the destination, one row is left for the destination.
  - A later rename of the destination directory, applied through `IndexUpdater`, takes the moved row along.

  Fix: take the spelling of the share from the stored volume, and of the directories from the stored parent,
  with the resolution `IndexUpdater` uses for a moved entry.
  Move that resolution to a function both can call when it is private today,
  and remove a differently spelled destination row as `remove_differently_spelled_destination` does.

#### 10.2 An unindexed destination is rejected after the transfer (P2, traced)

With `[daemon] paths` empty, `resolve_destination_target` (lines 612 to 618) counts every path that is not excluded
as in scope, also on a volume without a row.
`move_indexed_file_with` transfers the file (line 737), `reconcile_moved_file` then fails with
"Destination volume is not indexed" ([write_scope.rs](../crates/filefind-common/src/database/write_scope.rs),
lines 738 to 740), and the rollback copies the file back.
Every file of the batch is copied twice and nothing is moved.
The rollback cannot be interrupted, and the only copy of the file is on the other volume in between.

- [x] **10.2** `filefind-cli: decide where a move is indexed before it starts`

  Tests: a move to a directory on a volume without a row, with `paths` empty.
  The files are moved once, their source entries are removed, and no rollback runs.
  A move to an indexed volume keeps its entries, and a move out of the configured `paths` removes them, as today.

  Fix: resolve the destination once in `move_files`, before the prompt.
  A destination without an indexed volume is out of scope, so the entries of the moved files are removed.
  Say in the move plan that the moved files leave the index.
  Update the sentence about unindexed volumes in `crates/filefind-cli/README.md` (line 273).

#### 10.3 Smaller items

- [x] **10.3** `filefind-cli: filter duplicates by the mapped drive` (P3, traced)

  `entry_matches_drives` (`query.rs`, lines 266 to 280) compares the first letter of the stored path,
  so `duplicates -d X` drops every file of a share that is mapped to "X", while a search maps the path first.
  Test: a duplicate group on a mapped share is found with `-d X` and printed with the mapped path.
  Fix: map the paths before the filter, in the direct backend and in the request to the daemon
  (`memory_index/search.rs`, lines 316 to 331).

- [x] **10.4** `filefind-cli: create the destination after the confirmation` (P3, traced)

  `move_files` (`mover.rs`, lines 160 to 164) creates the destination directory before the prompt,
  and it stays after "n" or when every file is skipped.
  Test: a cancelled move and a move without files leave no new directory.
  Fix: plan against the path, and create the directory after the confirmation.
  The free space check then asks the nearest existing parent.

- [x] **10.5** `filefind-cli: say that Ctrl+C stops the current copy` (P3, traced)

  The handler prints "Aborting after current file completes" (`mover.rs`, lines 243 to 248),
  while the copy stops at the next chunk (`mover/transfer.rs`, lines 100 to 129).
  The source is kept and the partial copy is removed, so the behavior is safe and the text is wrong.
  Test: a copy that is aborted between chunks leaves the source and no partial file, and the message says so.
  Fix: correct the message, `README.md` (line 259), and the moving section of `crates/filefind-cli/AGENTS.md`.

- [x] **10.6** `filefind-cli: describe the web command in the README` (P3, traced)

  The usage block of `crates/filefind-cli/README.md` (lines 30 to 35) lacks `web`
  and has an old description of `duplicates`. The root `README.md` is current.
  Replace the block with the output of `cargo run --bin filefind -- -h`, and add the options of `web`.
  A documentation task, so it has no test.

- [x] **10.7** `common: replace control characters in printed names` (P3, traced for the output path)

  `Hyperlinker::wrap` (`hyperlink.rs`, lines 114 to 123) and the display code print names as they are.
  A name with ESC or BEL can end the link early and write its own sequences.
  Windows forbids such names, so this concerns Unix roots and some shares.
  Tests: a name with ESC, BEL, and a newline is printed with a visible replacement, in plain output and inside a link,
  and the link target keeps its percent encoding.
  Fix: a helper in `cli_tools_common` that returns the text borrowed when it has no control characters,
  used by the result display of `filefind`.

- [x] **10.8** `filefind-cli: treat an empty FILEFIND_IPC_PATH as unset` (not verified)

  `query.rs` (line 49) tests `var_os(...).is_some()`, while `web.rs` ignores an empty value.
  Read `cli_tools_common::ipc` first.
  When an empty value makes the query backend skip the fallback or reach the real daemon, add the test and the fix.
  Otherwise write the result here and tick the task.

### 11. The web dashboard

#### 11.1 The dashboard can be framed (P2, traced, not tried in a browser)

No response carries `X-Frame-Options` or a `frame-ancestors` policy,
and `validate_request_authority` in [state.rs](../crates/filefind-web/src/state.rs) (lines 216 to 238)
checks `Origin` only when the header is there.
A page of another site can show the dashboard in a frame and have the user click "Trash", "Prune", or "Pause".
Its `<img>` requests to `/api/search` are served too, each a scan of the index.

- [x] **11.1** `filefind-web: forbid framing and cross-site requests`

  Tests in `tests/route_tests.rs`:

  - Every response, also an error and an asset, carries `X-Frame-Options: DENY`
    and `Content-Security-Policy: frame-ancestors 'none'`.
  - A request with `Sec-Fetch-Site: cross-site` is refused on an API route, and one with `same-origin`,
    `none`, or no such header is served.
  - The shell page is still served for a navigation.

  Fix: one response layer for the headers and one check of the fetch metadata next to the authority check.

#### 11.2 Smaller items

- [x] **11.2** `filefind-web: keep the event stream open without a shutdown signal` (P3, traced)

  `AppState::with_authority` (lines 176 to 187) drops the sender of its shutdown channel,
  so `daemon_events_handler` (`routes/daemon.rs`, lines 77 to 89) ends the stream
  before its first event for a router built without `with_shutdown`.
  Test: the stream of `build_router(AppState::new(..))` delivers a status event.
  Fix: keep the sender in the state, or treat a closed channel as no signal.

- [x] **11.3** `filefind-web: answer the health probe without syncing the index` (P3, hypothesis for the timing)

  `/api/health` waits for `daemon_status()` (`routes.rs`, lines 198 to 212), which can drain the queue
  and reload the index.
  Past the 300 ms of the probe (`web_health.rs`, line 16), a running dashboard is reported as another listener.
  Test: with a source whose status call blocks, the health route still answers.
  Fix: answer from the state the server already holds.

- [x] **11.4** `filefind-common: probe the host that the server binds` (P3, traced)

  `probe_existing_server` (`web_health.rs`, lines 79 to 101) uses the configured host as written,
  while the server maps an empty host to "127.0.0.1", so `host = ""` never finds the running dashboard.
  The `Host` header is built from the untrimmed value.
  Test: an empty and a padded host find a server on the loopback address.
  Fix: one normalization for the bind, the probe, and the header, used by the CLI, the daemon, and the tray.

- [x] **11.5** `filefind-web: respect locks on the files of a moved or trashed directory` (P3, traced)

  The web actions lock only the path of the directory (`actions.rs`, lines 161 to 171 and 350 to 373),
  and `try_acquire` compares whole keys (`crates/db/src/locks.rs`, lines 353 to 359).
  A file that `vconvert` or `filemove` holds inside the directory does not stop the action.
  Test: with a lock on `dir/file.mkv` held by another owner, trash and move of `dir` are refused with its owner named.
  Fix: a query in `ActiveLockStore` for live locks below a path, used for directories.
  This changes `db`, so run the tests of every crate that uses the locks.

- [x] **11.6** `filefind-web: focus the confirm button of a dialog` (P3, traced, not tried in a browser)

  `openModal` (`web/src/modal.ts`, lines 108 to 167) focuses only a text input.
  The trash dialog has none, so the focus stays on the row button behind it,
  Enter opens the dialog a second time, and one click then sends two trash requests.
  Tests in the Bun unit tests: the confirm button has the focus, a second `openModal` while one is open does nothing,
  and Enter confirms once.
  Fix in `modal.ts`, with the rebuilt bundle.

### 12. The tray

- [x] **12.1** `filefind-tray: replace a dashboard that no longer fits the daemon` (P2, traced)

  `open_web_ui` in [app.rs](../crates/filefind-tray/src/app.rs) (lines 624 to 650)
  fails on `ReuseDecision::Incompatible` and keeps the process it started itself.
  After the daemon starts, the offline dashboard of the tray is such a case, and "Open Web UI" only logs an error
  until the tray quits.
  The other way round, a dashboard that talks to a stopped daemon is reused and every data call fails,
  since `evaluate_server_reuse` ([web_health.rs](../crates/filefind-common/src/web_health.rs), lines 161 to 168)
  accepts it.
  With `port = 0` the probe is skipped, and each click stops the working dashboard of the click before (lines 326 to 339).

  Tests, on a decision function taken out of `open_web_ui` so that no process is started:

  - An incompatible dashboard that the tray owns is stopped and a new one is started.
  - An incompatible dashboard that something else owns gives the error, as today.
  - A dashboard with the daemon as its source and no daemon running is not reused.
  - With `port = 0`, a running dashboard of the tray is opened again and not replaced.

  Fix: the rule for the stopped daemon goes into `evaluate_server_reuse`, with tests in `web_health.rs`,
  and the tray remembers the address of the process it started.

### 13. The daemon commands and tests

- [x] **13.1** `filefind-daemon: pass the log options to the background daemon` (P3, traced)

  `spawn_background_daemon` (`commands.rs`, lines 409 to 426) passes only `--rescan` and `--web`,
  so `filefindd -l debug start` logs at the level of the config file.
  Test: the arguments built for the child hold the log level and the verbose flag that were given.
  Take the argument list out of the function for it.

- [x] **13.2** `filefind-daemon: keep the lifecycle test logs out of the home directory` (P3, confirmed on this machine)

  `windows_daemon_lifecycle_tests.rs` (lines 141 to 154) sends the output of the daemon to a file,
  so the daemon logs to `get_log_directory()`, which is below the real home directory on Windows.
  Nine log files in `~/logs/filefind` hold lines of the test pipes.
  Test: a lifecycle run leaves the log in the temporary directory of the test.
  Fix: an environment variable `FILEFIND_LOG_DIR` that `get_log_directory` prefers, set by the tests
  and by `isolated_command`.
  Document it next to `FILEFIND_DB` in `crates/filefind-common/AGENTS.md`
  and in the testing section of the root `AGENTS.md`,
  and correct the module doc that says the daemon writes no log file.
  The existing files in the home directory are the user's to delete.

### 14. Local users and elevation

Both items concern other accounts and other programs on the same computer.

- [x] **14.1** `common: keep interactive users from creating instances of a pipe` (P2 with several users, hypothesis)

  `IpcAccess::InteractiveUsers` in [server.rs](../crates/common/src/ipc/server.rs) (line 296)
  grants `GRGW` to interactive users.
  For a pipe, generic write includes the right to create an instance,
  so another logged-in user could serve a share of the connections to the daemon pipe with forged answers.
  Test on Windows: clients still connect and exchange messages of every size with both access levels,
  and the security descriptor read back from the pipe grants interactive users no instance creation.
  A refusal for another account cannot be tested from one process. Say so in the commit body.
  Fix: grant the access mask `0x12019b`, which is generic read and write without that right.
  `filemove` and `filemove-gui` use `IpcAccess::Owner` and are not affected. Run their tests anyway.

- [x] **14.2** `filefind-web: describe what a local process can do through the dashboard` (P2 by design)

  The CSRF token guards against browsers only.
  Any local process can read it from `GET /` and post a move or a trash without an `Origin` header
  (`state.rs`, lines 245 to 266).
  The embedded dashboard runs in the daemon, which the tray starts with administrator rights,
  so a process without those rights can move indexed files into protected directories.
  The risk is accepted for a computer with one user, see "Decisions", so the code stays as it is.
  A documentation task, so it has no test.

  Describe in the filefind section of the root `README.md`, in `crates/filefind-web/README.md`,
  and next to `[web] enabled` in the example `filefind.toml`:

  - The token and the `Host` and `Origin` checks protect against websites in a browser,
    and not against programs that run on the computer.
  - The dashboard inside the daemon trashes and moves files with the rights of the daemon,
    which are administrator rights when the tray started it.
  - On a computer with several users or with programs that are not trusted,
    leave `[web] enabled` off and use `filefind web`, which runs with the rights of the user who starts it.

  Read `actions.rs` and `source.rs` first and confirm that `filefind web` next to a running daemon does its trash
  and its moves in its own process. Write what was found in the commit body.
  Add the same three points to the notes on `state.rs` in `crates/filefind-web/AGENTS.md`.

### 15. Full verification

- [ ] **15.1** Run the full checks of `.agents/commands/all-checks.md` on Windows and fix what they find:

  ```shell
  cargo clippy --fix --allow-dirty --workspace
  cargo clippy --fix --allow-dirty --workspace --tests
  cargo fmt
  cargo clippy --workspace --all-targets -- -Dwarnings
  cargo build --workspace
  cargo check -p filefind-common --no-default-features
  cargo test --workspace
  bun run --cwd crates/web verify
  bun run --cwd crates/web build
  prek run --all-files
  ./mutants.sh --target filefind-common
  ./mutants.sh --target filefind-daemon
  ```

  `clippy --fix` on Windows can strip imports that only Unix code uses, so read its diff before committing.
  Run the tests on macOS or Linux as well before the work counts as done,
  since tasks 2.3, 6.4, 7.1, 7.3, 9.5, and 10.7 have Unix cases that Windows does not run.
  Run `cargo bench --bench database -- --quick` and `cargo bench --bench walk -- --quick` after tasks 5.1 and 9.4.
  Confirm that `crates/filefind-cli/README.md` and the root `README.md` match `filefind -h` and `filefindd -h`,
  and that `filefind.toml` lists every option of `config.rs`.
  Report what could not run on this host as not checked, never as passed.

  State on 2027-01-02: every check above passes on Windows, and the benchmarks show no slower search.
  The mutation runs covered the lines that the tasks changed, 84 mutants, and every viable one is caught.
  The full presets did not run, since their build copies need more free disk space than this computer has.
  The tests on macOS or Linux are not checked and keep this task open.

## Order of work

1. Task 1, since it is the only finding that loses files, and it is small.
2. Task 3 before task 2.6.
   The stale bookmark of task 3 is one cause of the repeated scans, and 3.3 changes the monitor that 2.1 and 2.2 touch.
   Then 2.1 to 2.5 in order, and 2.6 after them, since it bounds what the others leave.
   2.7 comes last in the group, since it is not a defect and builds on 2.1 and 2.4.
3. The remaining P2 tasks: 4.1, 4.2, 5.1, 5.2, 5.3, 6.1, 6.2, 7.1, 7.2, 10.1, 10.2, 11.1, and 12.1.
   They are independent of each other, except that 10.1 and 6.2 both touch the destination handling of `IndexUpdater`.
4. Task 14.
5. The P3 tasks in any order. 9.3 comes after 3.2, and 11.4 before 12.1 when both are open.
6. Task 15 at the end, and the scoped checks after every task before it.

## Decisions

The owner of the repository made these decisions on 2027-01-02, and the tasks above follow them.

- **Recovery scans are incremental.**
  Task 2.6 makes the recovery scan incremental.
  The current code asks for a clean scan, perhaps to drop rows whose delete records were lost.
  An incremental scan handles that for NTFS volumes, by the journal or by replacing the volume,
  and the pruner handles it for the others.
  When a case turns up that only a clean scan repairs, keep the clean scan for the failed drive alone and note it here.
  Rejected: a clean scan of the failed drive alone, and the clean scan of every root with only a backoff.
- **The entries of a disk that shared a drive letter are kept.**
  Task 3.2 keeps the entries of the retired volume and marks it offline, as for a disconnected drive.
  Their paths start with a letter that now shows another disk.
  Rejected: deleting them when the new serial arrives, which loses the index of a disk that comes back.
- **`filefind` fails on a config that does not parse.**
  Task 7.2 makes `filefind` exit with the error, as the daemon does,
  and the tools that queue changes return a warning and queue nothing.
  Rejected: printing the error and going on with the defaults,
  which can search another database than the one the user set.
- **The risk from other local programs is accepted and documented.**
  Task 14.2 changes no code and describes the risk,
  with the advice to leave the embedded dashboard off on a computer with several users.
  Rejected: a read-only dashboard inside a daemon with administrator rights behind a new option,
  and a required same-origin `Origin` or `Sec-Fetch-Site` header on every post,
  which stops simple scripts and not a determined process.
  Task 14.1 is independent of this decision and stays.
- **Only the root that was offline is scanned when it comes back.**
  Task 2.7 replaces the scan of every root at the short retry interval with a check of the missing roots
  and a scan of the one that is back.
  It changes the scanner interface, which is why the review left the retry alone.
  Rejected: keeping the retry as it is, and only retrying less often.

## Out of scope

- `drain_next_batch` (`index_queue.rs`, lines 214 to 224) takes the write lock before it knows that the queue is empty.
  The daemon asks `pending_count` first. The CLI and the index read could do the same, and no finding depends on it.
- `glob_matches` (`scope.rs`, lines 816 to 821) compares a literal "*" in a name before the wildcard,
  and `get_volume_prefix` (`lib.rs`, lines 295 to 313) returns nothing for a verbatim UNC path.
  Neither has an effect through a current caller.
- The Windows client in `crates/common/src/ipc/client.rs` (lines 97 to 103) joins its worker without a bound
  after a timeout. The window is between two reads of one answer.
- Names with an unpaired surrogate get size 0 from an MFT scan. The index stores UTF-8, so they cannot be read back.
- A directory create or rename record walks the whole directory again. That is a cost and gives correct entries.
- The test modules that the review read only by name, the fixture data of the daemon, the benchmarks,
  `icons.rs` of the tray, and `types.ts`, the styles, and the build script of the web frontend.
- The log files that earlier test runs left in `~/logs/filefind`.

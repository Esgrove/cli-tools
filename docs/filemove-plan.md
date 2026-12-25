# filemove implementation plan

A copy and move handler for Windows in the style of TeraCopy Pro,
built on the file handling, locking, and index code this workspace already has,
with a GUI on gpui-kit that reuses code from the AudioBatch Rust application.

## Goal

- A copy and move engine with parallel transfers, verification, pause, resume, and error recovery.
- A command line tool and a GUI with a job queue, both driving the same engine.
- The filefind index follows every transfer without a rescan.
- Explorer hands its copies and moves to the tool, for Ctrl+C or Ctrl+X followed by Ctrl+V, and for drag and drop.

## What exists and what is missing

### Reused as is

| Need | Existing code |
| --- | --- |
| Rename first, verified copy and delete across devices | `cli_tools_common::safe_move_file_with_progress`, `move_file_by_copy` |
| Staged copy to a temporary sibling, published only when complete | `create_unique_sibling_file`, `publish_copy` in `common/src/file_handling` |
| Source identity check before deleting a moved source | `RegularFileIdentity`, `dispose_verified_regular_file` |
| Collision policy and batch target reservations | `OverwritePolicy`, `TargetReservations` |
| Chunked copy with progress and stop | `file_handling/progress_copy.rs`, `CopyProgress` |
| Same file, same entry, and case only rename detection | `file_handling/identity.rs` |
| Network drive detection, free space, read only volumes | `common/src/drive.rs` |
| Volume comparison by drive letter or UNC share | `filefind_common::get_volume_prefix` |
| BLAKE3 hashing with progress | `cli_tools_media::file_hash` |
| Cross tool file locks with heartbeats | `cli_tools_db::locks::ActiveLockStore::try_acquire_each` |
| Persistent state in the shared database | `cli_tools_db::store`, `PostcardValue`, per component schema versions |
| Index updates for moves and removals | `PathChange`, `filefind_common::enqueue_default` |
| Parallel directory walk that tolerates slow shares | `filefind_common::walk` |
| Framed postcard IPC over a named pipe, single instance by exclusive pipe | `filefind_common::ipc`, `filefind-daemon/src/ipc_server.rs` |
| Light and dark color tokens for a native UI | `cli_tools_web::palette` |
| Reveal in Explorer, open with the default application | `common/src/desktop.rs` |
| Observer traits that keep libraries free of printing | `dirmove::MoveObserver`, `vconvert::ConvertObserver` |

### Reused from AudioBatch

The GUI of AudioBatch, `crates/gui` in that repository, is built on gpui-kit 1.1.0 with `gpui` 0.3.0.
AudioBatch already depends on cli-tools for `cli-tools-serato`, so the code is ported into this workspace
and the dependency never points the other way.

| Need | AudioBatch code to port or follow |
| --- | --- |
| Applying a palette as a gpui-kit theme, following the system appearance, tooltips | `src/theme.rs` |
| Application start, logging, and the window options | `src/main.rs` |
| Handing a second launch to the running app | `src/single_instance.rs`, as the pattern for the pipe hand off |
| Custom painted graphs in a row | `src/waveform/render.rs` and `waveform/geometry.rs`, for the speed graph |
| A virtual list that renders only visible rows | `src/results.rs` with the gpui-kit `TableDelegate`, for the file list of a job |
| Progress of a run and its failures | `src/operation_run.rs` |
| Actions, shortcuts, and menus | `src/menus.rs` |
| A settings window, and window state saved between launches | `src/settings_window.rs`, `src/settings.rs`, `app/panel_widths.rs` |
| Reaching the UI thread from worker threads | The `UiDispatcher` and `UiJobs` pattern of `app/mod.rs` |
| An image of the window for layout checks | `src/snapshot.rs` and the `snapshot` feature |
| GUI tests that drive the real view | gpui-kit `TestWindowExt`, `TestEventExt`, `TestQueryExt`, `src/control_ids.rs`, `src/test_helpers.rs` |
| The icon and version resource of the executable | `build.rs` with `winresource` |
| A hand written `IDataObject` with `CF_HDROP` | `src/file_drag/windows.rs`, as the test data object of the shell extension |
| Keeping gpui-kit and its `gpui` pins current | The `/update-gpui-kit` command |

### Gaps

1. There is no copy operation with progress, only moves. `copy_file_with_times` and `copy_dir_recursive` report nothing.
2. Every existing transfer loop is sequential and single threaded.
3. The copy loop is a buffered 1 MiB read and write.
   It keeps no creation time, alternate data streams, or ACLs on Windows, and it does not preallocate the target.
4. Four places move files with their own loop:
   `common`, `dirmove/src/mover.rs`, `filefind-cli/src/mover`, and `filefind-web/src/actions.rs`.
5. `PathChange` has only `Moved` and `Removed`, and the updater never adds entries.
   A copy, or a move from a folder outside the index, reaches the index only through the daemon.
   That works on NTFS volumes with the USN journal.
   On a NAS that rejects change notifications it waits for the periodic scan.
6. The workspace has no GUI toolkit, only `tray-icon`.
   gpui-kit is a large dependency, so only `filemove-gui` depends on it,
   and its effect on the workspace build time and the size of `target/` is measured in spike 0.1.
7. The workspace has no COM, clipboard, or registry code,
   and the `windows` feature list has no Shell, COM, Registry, or DataExchange features.
8. Nothing stores a job queue.

## Architecture

```text
 Explorer: Ctrl+V, drag and drop, context menu          terminal
        |                                                   |
        v                                                   v
 filemove_shell.dll  --starts-->  filemove.exe  <-----------+
 (thin COM shim)                      |
                                      |  named pipe, framed postcard
                                      v
                               filemove-gui.exe
                         (single instance, owns the job queue)
                                      |
                          cli-tools-filemove library
              job model, planner, scheduler, workers, journal, observer
                 |                    |                     |
     common::file_handling       db::locks, store     media::file_hash
     (copy primitives)                |
                                      v
                  PathChange batches -> filefind_common::enqueue_default -> filefindd
```

### Crates

| Directory | Package | Output | Contents |
| --- | --- | --- | --- |
| `crates/filemove/` | `cli-tools-filemove` | library and `filemove` binary | Engine in the library, CLI behind the default `cli` feature |
| `crates/filemove-gui/` | `cli-tools-filemove-gui` | `filemove-gui` binary | Queue host, window, settings |
| `crates/filemove-shell/` | `cli-tools-filemove-shell` | `filemove_shell.dll` (`cdylib`) | Explorer shell extension, Windows only |

Platform neutral copy primitives go into `cli-tools-common`, next to the code they extend.
The engine and the CLI build on Windows and macOS.
The Windows fast paths sit behind `cfg(windows)` with a portable fallback.
The shell extension is Windows only.

The CLI runs the engine in process when no GUI is running or when `--no-gui` is given.
Otherwise it hands the job to the GUI over the pipe and exits, which keeps the Explorer path instant.

## Engine design

The library reads no CLI arguments and prints nothing.
It reports through a `TransferObserver` trait and asks questions through a `ConflictResolver` trait,
in the way `dirmove` and `vconvert` already do.

### Library modules

- `job.rs` - `TransferJob`, `Operation` (copy or move), `JobId`, `JobState`, and `TransferOptions`
- `options.rs` - `VerifyMode`, `ConflictPolicy`, thread counts, and what metadata to keep
- `planner.rs` - Expanding the sources into a file list while the transfer already runs, totals,
  the free space check, the whole directory rename fast path, and target reservations
- `drives.rs` - `DriveType` (`nvme`, `ssd`, `hdd`) with its read slots, write slots, and threads,
  and resolving the drive and type of a path from the config and from detection
- `scheduler.rs` - Which waiting job may start, from the read and write slots of the drives each job touches
- `transfer.rs` - Moving or copying one file: rename, staged copy, verify, publish, and source disposal
- `pipeline.rs` - The reader, hasher, and writer stages of one large file, and the small file worker pool
- `conflict.rs` - Conflict policies, the keep both naming, and the `ConflictResolver` trait
- `control.rs` - Pause, resume, and cancel signals checked between chunks,
  and the drain signal that lets the files in flight finish and starts no others
- `retry.rs` - Which errors are transient, and the backoff between attempts
- `observer.rs` - The `TransferObserver` trait and the events and snapshots it carries
- `journal.rs` - The queued and running jobs with their order and per file outcomes, stored in `cli-tools.redb`
- `index_sync.rs` - Collecting `PathChange` records and handing them out in batches
- `protocol.rs` - The pipe commands and responses between the CLI, the shell shim, and the GUI

### Scheduling

A job reads from the drives of its sources and writes to the drive of its target.
Every drive has one of three types, and the type sets how many jobs may read from it and write to it at once.

| Type | Jobs reading | Jobs writing | Threads per job | Meaning |
| --- | --- | --- | --- | --- |
| `nvme` | several | several | many | Several jobs in and out at the same time |
| `ssd` | 1 | 1 | a few | One job in and one job out at the same time |
| `hdd` | 1 in total | shared with reading | 1 | A single job at a time, in either direction |

The scheduler starts a waiting job when every drive it touches has a free slot in the direction the job needs.

- A job takes a read slot on each source drive and a write slot on its target drive.
  A copy within one drive takes both slots of that drive, which an `hdd` grants as its single slot.
- The worker count of a job is the smaller of the thread counts of its source and target types,
  so an `nvme` to `hdd` job writes with one thread.
- A move within one volume is a rename. It takes no slot and runs at once.
- The numbers in the table are defaults. The config can change the slots and threads of each type.
- A waiting job names the job that holds the slot it needs, as TeraCopy does with "Awaiting job 4".
- The order of the waiting jobs is their start priority.
  Among the jobs whose drives have a free slot, the one highest in the queue starts first.
- A job never overtakes a job higher in the queue that waits for one of the same drives.
  This keeps a job that needs two busy drives from waiting forever behind a stream of smaller jobs.
- The user can reorder the waiting jobs and force a job to start.
  A reorder recomputes what every waiting job waits for, and the journal stores the new order.
- A global limit caps the running jobs.

The type of a drive comes from the config first and from detection second.

- The config maps a drive letter or a UNC share to a type.
- A local drive without a config entry is detected:
  an NVMe bus is `nvme`, any other disk without a seek penalty is `ssd`, and the rest are `hdd`.
- A network share cannot be detected, so it gets the configured default type, which is `hdd` unless changed.
  A mapped drive letter and its UNC path count as the same drive.
- Two volumes on one physical disk share its slots.
  When the config gives them different types, the slower one applies and a warning says so.

```toml
[filemove]
# Type of the drives that are neither listed below nor detectable, such as network shares
default_drive_type = "hdd"
# Running jobs across all drives
max_jobs = 4

[filemove.drives]
"C:" = "nvme"
"D:" = "hdd"
"S:" = "ssd"
"Z:" = "nvme"
'\\nas\backup' = "hdd"

[filemove.drive_types.nvme]
read_jobs = 4
write_jobs = 4
threads = 16

[filemove.drive_types.ssd]
threads = 4
```

Inside a job there are two kinds of work.

- Small files go to a pool of workers, since open, create, and close dominate their cost.
  This is where a network share gains the most.
- A large file runs as a pipeline of a reader, a hasher, and a writer thread with a bounded pool of large buffers,
  so reading the source and writing the target overlap.
- A same volume move is a rename.
  A directory whose target does not exist moves as one rename and one `PathChange::moved_directory`.
- The planner feeds the workers while it still walks the sources, so the first bytes move at once.

The thread counts, buffer sizes, and the size that separates small from large files come from benchmarks,
and each one stays configurable.
Memory is not a constraint, so buffers of 8 to 32 MiB per stage are fine.

### Copying one file on Windows

- Unbuffered sequential I/O for large files, so a 60 GB copy does not evict the file cache.
- Preallocating the target to its final size, which avoids fragmentation and fails early on a full disk.
- Keeping the modified and creation times and the attributes, and optionally alternate data streams and ACLs.
- Long paths through the verbatim prefix.
- The existing staging rule holds: bytes go to a temporary sibling and are renamed into place when complete,
  so a crash or a cancel never leaves a partial file under the final name.

`CopyFile2` is the baseline in the benchmark.
The pipeline replaces it only where the numbers show a gain.

### Verification

- `VerifyMode::None`, `Size`, or `Hash`.
- The source hash is computed from the bytes the reader stage already holds, so the source is read once.
- The target is read back unbuffered after the write is flushed, so the hash covers what the device stored.
- The read back of one file overlaps the copy of the next when the target drive is not an `hdd`.
- A mismatch keeps the source, removes the staged copy, and marks the file as failed.

BLAKE3 is the default, since the workspace already has it with SIMD and Rayon.
Other algorithms are only needed for writing checksum files that other tools read.

### Safety rules

- A move deletes the source only after the target is published and verified,
  and only when the source still has the identity that was opened for the copy.
- A file locked by another cli-tools process is skipped and listed, and every file in flight holds a lock.
- A failed file never stops the job. It is recorded, and the failed files of a job can be retried as a new job.
- Transient network errors are retried with a backoff before a file counts as failed.
- The journal is written before and after each file, so a job continues after a crash or a restart.

### Index updates

- Every completed move records `PathChange::moved_file` or `moved_directory`.
- The changes are queued with `enqueue_default` once a second while a job runs and at its end,
  so the index follows a long job instead of catching up when it finishes.
- A new `PathChange::Created` covers copies and moves from folders outside the index.
  The updater checks it against the configured scope in `filefind_common::scope`,
  so the exclude rules still decide what belongs in the index.
- The library only reports the changes. The CLI and the GUI queue them and show the warnings.

## Command line

Every argument has a short and a long option.

```text
filemove copy <SOURCE>... <TARGET>      Copy files and directories
filemove move <SOURCE>... <TARGET>      Move files and directories
filemove paste <TARGET>                 Transfer the files on the clipboard, as a cut or a copy
filemove drives                         List the drives with their types, configured or detected
filemove jobs                           List the jobs of the running queue
filemove pause|resume|cancel <JOB>      Control a job of the running queue
filemove register|unregister            Add or remove the Explorer integration for this user
filemove completion <SHELL>             Shell completions

  -V, --verify <none|size|hash>     Verification after each file
  -c, --conflict <ask|skip|overwrite|older|rename>
  -t, --threads <COUNT>             Small file workers
  -l, --list <FILE>                 Read the sources from a file, one per line
  -u, --unattended                  Never prompt, apply the conflict policy
  -g, --no-gui                      Run here with progress bars instead of queuing in the GUI
  -p, --print                       Show what would happen without changing anything
```

Without the GUI it shows one `indicatif` bar per running file and one for the job.
The first Ctrl+C stops after the files in flight, and the second quits, as in `filefind --move`.

Settings live in a `[filemove]` section of `cli-tools.toml`, including the drive types described under Scheduling.
`filemove drives` lists every drive with its type and whether the type was configured or detected.

## GUI

The reference is the TeraCopy Pro job list.
The window is built on gpui-kit, the same as the AudioBatch Rust application,
and `filemove-gui` is the only crate that depends on it.
The exact `gpui` and `gpui_platform` pins match the ones of the gpui-kit release, as in AudioBatch.

- One window with a row per job, and one process that owns the queue.
- A row shows the operation icon, the sources, the target, the current file, and the queue position.
- The status reads "Verifying", "Awaiting job 4", or "In queue".
- Pause, resume, and stop buttons per job, with Verify and Unattended toggles.
- Waiting jobs can be reordered by dragging the handle next to the queue position,
  and with move up, move down, move to top, and start now in the row menu and on the keyboard.
  Running jobs keep their place, and the "Awaiting job" texts update as soon as a row is dropped.
- On the right: time left, percent, speed, bytes done of total, verified count, and files left.
- The speed history is drawn as the background of the row, with a thin progress line along its bottom edge.
- The title bar and the taskbar button show the overall percent and speed.
- A job expands into its file list with a state per file.
  Files can be removed from a waiting job, and failed files retried.
- A conflict panel asks once per job and can apply the answer to all files.

### Closing and quitting

A setting chooses what the close button of the window does.

- `minimize`, the default: the window is minimized to the taskbar.
  Nothing quits and no transfer stops, so a click on the close button can never interrupt a job.
- `quit`: the app quits.
  With no transfer in progress it quits at once.
  With transfers in progress it first asks whether to stop them and quit, and does nothing when the answer is no.

Quit in the menu and its shortcut follow the same path as the `quit` setting,
so the app can always be quit when the close button only minimizes.

A confirmed quit stops gracefully:

- No new file starts, in any job.
- Every file that is being copied or moved is finished, verified, and published, and its index change is queued.
  No file is left half transferred.
- The window shows that it is finishing, with the files and bytes left.
  "Quit now" in that view cancels the files in flight instead.
  That is safe, since a cancelled file leaves only a staged copy that is removed, and its source is kept.
- The jobs with files left stay in the journal with their order, and continue when the app starts the next time.
- Windows shutting down or signing out takes the "Quit now" path, since it does not wait for a large file.

```toml
[filemove]
# What the close button of the window does: "minimize" or "quit"
close_button = "minimize"
```

Rules that keep it responsive:

- The engine runs on its own threads, and the window only reads snapshots, at most ten times a second.
- The UI thread never touches the file system.
  A dead NAS can block a single metadata call for half a minute.
- The window repaints only while a job runs or an input arrives.
- Engine threads reach the UI thread through a dispatcher that the foreground executor drains, as in AudioBatch.

How it is built and tested:

- The theme is a gpui-kit theme configuration made from `cli_tools_web::palette`, following the system appearance.
- The speed graph is a custom painted element behind the row content, built like the AudioBatch waveform.
- The file list of a job is a gpui-kit table that renders only its visible rows.
- Dragging a row uses the drag and drop of gpui inside the window.
- The defaults come from `cli-tools.toml`. The window size and position are saved in the data directory.
- The row state, the formatting of speeds and times,
  and the speed history ring live in a view model module with plain unit tests.
- Workflows are tested by driving the real view with the gpui-kit test extensions,
  finding controls through constants in a `control_ids.rs`, with temporary storage and no real drives.
- A `snapshot` feature saves an image of the window for layout checks.

## Explorer integration

### How a tool takes over the Explorer copy

Windows has no supported way to replace the copy engine of Explorer.
`ICopyHook` only approves or vetoes folder operations and never performs them.

The open source tools that do take over, SuperCopier 2, Ultracopier, and Copy Handler, all use the same route,
and the registry entries of TeraCopy fit it too:

- Explorer performs a paste and a left button drop as a drop on the target folder.
- It builds the drop menu with the shell extensions registered under `shellex\DragDropHandlers` for
  `Directory`, `Folder`, and `Drive`, and then runs the default item of that menu without showing it.
- A handler that inserts its own item and makes it the default therefore receives the operation.
  One handler covers Ctrl+V, Shift+Insert, Paste in the context menu, a left drag, and a right drag.

What is known and what is not:

- The handler interfaces, `IShellExtInit` and `IContextMenu`, are documented, but only for the right button drag menu.
  Running the default item for a paste is undocumented behavior that has held since Windows XP.
- TeraCopy is closed source, so its exact path is an inference from its registry entries and its documentation.
- Whether Explorer on this Windows 11 build still asks the handlers for a paste is not confirmed.
  One Ultracopier report on Windows 11 with tabs says it does, one after a clean 24H2 install says it stopped.
- Whether Explorer loads these handlers from a per user registration is disputed.
  Ultracopier's source says only a machine wide registration works, while FastCopy registers per user.

Spike 0.2 answers the last two points before any integration code is written.

### Tiers

Each tier is useful without the next.

1. **Context menu entries, with no code inside Explorer.**
   Registry verbs for the user add "Paste with filemove" to folders and folder backgrounds,
   which runs `filemove paste` with the folder,
   and "filemove..." to files and folders, which opens the GUI with the selection and asks for the target,
   like the "TeraCopy..." entry.
   This machine uses the classic context menu, so the entries show directly in it.
   The Windows 11 menu, which needs a signed package for an entry, is not supported.
2. **The shell extension that takes over paste and drop.**
   `filemove_shell.dll` is the drop handler described above.
3. **A keyboard hook for Ctrl+V, only as the fallback.**
   It is built only if spike 0.2 shows that Explorer does not ask the handler,
   since it misses the context menu and depends on guessing the focused window and tab.

### Rules for the shell extension

- It does no file work. It hands the sources, the target, and the operation to the running GUI over the pipe,
  or starts `filemove.exe` with a list file, and returns at once. Blocking would freeze Explorer.
- It takes an operation only when all of these hold, and otherwise leaves the default item of Explorer alone:
  the integration is enabled, the bypass key is not held, the hand off target exists,
  the data comes from Explorer itself, and every source is a file system path.
  Zip folders, phones, and archive tools that drop temporary files stay with Explorer.
  A move within one volume is taken too, although it is only a rename, so its `PathChange` reaches the index.
  The bypass key is Scroll Lock by default and can be changed in the config.
  The enabled flag and the bypass key are stored in the registry by `register`, so the DLL reads no config file.
- It answers both ways Explorer may ask, for the default item only and for the full menu.
- Cut or copy comes from the "Preferred DropEffect" of the data object,
  and for a drag from the default item of Explorer.
- After taking a cut it reports the operation to the data object in the way that keeps Explorer from deleting the sources,
  since the engine removes them itself once each file is verified.
- Every COM method and export catches panics and returns a failure,
  so a bug falls back to Explorer instead of ending it.
- Source paths are read into buffers sized for them, never into `MAX_PATH` buffers.
- The DLL is small and changes rarely, and it is installed under a versioned file name,
  since Explorer keeps a loaded DLL locked until it restarts.
- It is a 64 bit DLL registered through the registry, not through a package.

### Limits to accept

- Programs that call `IFileOperation` themselves, such as Everything 1.5, bypass the handler.
- Operations the tool performs are not on the undo list of Explorer.
- A target that needs administrator rights fails with access denied.
  Hold the bypass key for those, so Explorer copies with its own elevation prompt.
- An elevated program ignores a per user registration.

## Phases

Each numbered task is one commit unless it says otherwise.
The text in backticks after a task number is its commit summary, and every commit gets a short body saying what and why.

### Rules for every task

- Stage explicit paths. Do not amend or push.
- Before each commit, run on the touched package:
  `cargo fmt`, `cargo clippy -p <package> --all-targets -- -Dwarnings`,
  `cargo nextest run --workspace -E 'package(<package>)'`, `rsorder`, `slb` on the touched sources and Markdown,
  and the `prek` hooks.
- A task
  that touches `common`, `db`, or `filefind-common` also runs `cargo clippy --workspace --all-targets -- -Dwarnings`
  and `cargo nextest run --workspace`.
- Every new file starts with `//!` documentation, every struct and function has a docstring,
  items follow the order in `.agents/rules/code-organization.md`, and no production code uses `unwrap`.
- Tests are root level `#[cfg(test)] mod test_*` modules, build trees with `TempTree`, and never write to the terminal.
  CLI tests set `CLI_TOOLS_CONFIG`, `FILEFIND_DB`, and `FILEFIND_CONFIG` for every binary run.
- Every optimization lands with the benchmark that shows its gain.
- Each phase that adds modules ends with a guideline pass over its changed files, as in `/guidelines-review`.
- `clippy --fix` on Windows removes imports that only the Unix branches use.
  Review its diff in every file with `cfg(unix)` code, since this machine cannot check those branches.

### Phase 0: spikes and decisions

No commits to `main`. Each spike is a throwaway branch that answers one question.

- 0.1 GUI: a gpui-kit window with ten job rows and an animated speed graph behind each.
  It confirms that a row can be dragged to a new position
  and that the close button can be turned into a minimize,
  and it measures the time from launch to the first frame, which every paste pays when the app is not running,
  the idle CPU use,
  and what gpui-kit adds to the workspace build time and to `target/`.
  If the build cost is too high for everyday `cargo` runs,
  the GUI crate leaves the default workspace members and is built by the install and check tasks.
- 0.2 Shell extension: the smallest Rust `cdylib` drop handler that logs every call and takes the default item.
  It answers three questions on this Windows 11 build:
  whether Explorer asks it for Ctrl+V and for a left button drop,
  whether it asks for the default item only or for the full menu,
  and whether a per user registration is enough or a machine wide one is needed.
  If Explorer never asks, tier 2 is replaced by the keyboard hook of tier 3 and phase 7 is replanned.
- 0.3 Copy speed: `CopyFile2` against a reader and writer pipeline, on NVMe, on a hard disk, and to the NAS,
  with 1 to 16 threads each, to set the default slots and threads of the three drive types.

### Phase 1: `common`, copy primitives

- 1.1 `common: benchmark the chunked copy` adds `crates/common/benches/copy.rs` with a generated 1 GiB file
  and a tree of 5000 small files, as the baseline for this phase.
  It also adds the bench to the lists in `AGENTS.md`.
- 1.2 `common: copy a file with progress` adds a public staged copy with `OverwritePolicy`,
  `CopyProgress`, and a `CopyOptions` struct, in `file_handling/copy.rs`.
  Tests: every policy outcome, a stopped copy leaves nothing behind, the times are kept, a symlink source.
- 1.3 `common: copy large files through a reader and writer pipeline`
  adds `file_handling/pipelined_copy.rs`, behind a new `transfer` feature.
  It takes a callback that sees every chunk, so a caller can hash without `common` depending on a hash crate.
  Windows uses unbuffered handles with aligned buffers and preallocates the target.
  Tests: sizes around the sector and buffer boundaries, a property test over sizes, a stop between chunks.
  The FAT volume test runs when `CLI_TOOLS_TEST_FAT_VOLUME` is set.
  The bench gains this path and `CopyFile2`.
- 1.4 `common: keep the creation time and alternate data streams on Windows`.
  Tests: a `Zone.Identifier` stream survives a copy on NTFS, and a target without stream support still succeeds.
- 1.5 `common: detect the physical drive behind a path` adds to `drive.rs` the identity of the drive,
  which is the physical disk of a local volume or the server and share of a network path,
  and what can be detected about it: the bus type and whether it has a seek penalty.
  Tests: the pure parts, a mapped letter and its UNC path giving one identity,
  and a query of the temporary directory's volume.

### Phase 2: `filemove` library, the engine

- 2.1 `filemove: add the crate with the job model` with `Cargo.toml`, `README.md`, `lib.rs`, `job.rs`, and `options.rs`.
- 2.2 `filemove: plan a transfer from its sources` adds `planner.rs`.
  Tests: nested trees, a source inside its target and the reverse, the directory rename fast path,
  two sources with the same name, and a property test of the target path mapping.
- 2.3 `filemove: resolve name conflicts` adds `conflict.rs`.
  Tests: every policy, and a property test that keep both names never collide.
  Each shrunk failure becomes a unit test.
- 2.4 `filemove: transfer one file with verification` adds `transfer.rs` and `retry.rs`.
  A small backend trait is the seam for injected errors and delays.
  Tests: a mismatch keeps the source, a move deletes the source only after verification,
  a file locked in a temporary lock database is skipped, and a transient error is retried.
- 2.5 `filemove: run a job on worker threads` adds `pipeline.rs`, `control.rs`, and `observer.rs`.
  Tests with a recording observer: totals, pause holds progress, cancel leaves a consistent tree,
  and a drain finishes the files in flight, starts no other file, and reports the rest as left.
  `crates/filemove/benches/transfer.rs` copies 5000 small files with 1, 4, 8, and 16 workers,
  locally and with a modeled delay per file, and one large file with and without hashing.
- 2.6 `filemove: resolve drive types from the config and detection` adds `drives.rs`.
  Tests: a config entry wins over detection, a share gets the default type,
  two volumes of one disk with different types take the slower one, and the slot and thread overrides apply.
- 2.7 `filemove: schedule jobs by drive type` adds `scheduler.rs` as pure logic over drive identities and types.
  Tests, as a table of cases:
  two jobs out of one `hdd` run one after the other,
  an `ssd` runs one job in and one job out together and makes a second reader wait,
  an `nvme` runs several each way up to its limits,
  an `hdd` to `nvme` job and an `ssd` to the same `nvme` job run together,
  a copy within one `hdd` blocks that drive,
  a rename within a volume starts at once,
  and reordering and force start.
  Property tests: no slot limit is ever exceeded, no job overtakes a higher job waiting for the same drive,
  and every job eventually starts.
- 2.8 `filemove: journal jobs in the shared database` adds `journal.rs` with its own schema version.
  Tests: a job continues after a simulated crash, the queue order survives a restart,
  and a finished job leaves the journal when it is cleared from the list.
- 2.9 `filemove: collect index changes in batches` adds `index_sync.rs`.
- 2.10 `build: add a filemove mutation testing preset` for the planner, the conflict naming, and the scheduler.

### Phase 3: `filemove` command line

- 3.1 `filemove: add the copy and move commands` adds `src/bin/filemove/` with the arguments,
  the `[filemove]` config with the drive types, the `drives` command,
  the reporter with progress bars, and the Ctrl+C handling.
  Tests run the binary with `Command::output()` on nested trees, in print mode and for real,
  and check that `drives` shows a configured type for a drive named in a temporary config.
- 3.2 `filemove: queue index changes while a job runs`.
  Tests with `IndexFixture`: moved files and a moved directory are at their new paths in the index,
  and `pending_change_count` shows the run queued them.
- 3.3 `docs: describe filemove` updates `README.md` with the `-h` output, `cli-tools.toml`,
  and the project structure in `AGENTS.md`.

The tool is usable from a terminal after this phase.

### Phase 4: index entries for copies

This fixes gap 5, so the reproducing test comes first.

- 4.1 `filefind-common: test that a queued copy reaches the index`
  adds a failing `IndexFixture` test for a new file below an indexed root.
- 4.2 `common: add a created path change` adds `PathChange::Created` with the size and modified time,
  so applying it needs no file system call, and updates every `match` on `PathChange`.
- 4.3 `filefind-common: add created entries from queued changes`.
  The queue record format gets a version step, so a batch written by a newer tool is never dropped by an older reader.
  The updater inserts or updates the entry only when the path is inside the configured scope.
  Tests: the test of 4.1 passes, an excluded path and a path outside every root are ignored,
  and an overwritten file gets its new size.
  The `index_updates` bench gains a created case.
- 4.4 `filefind-daemon: apply created changes to the memory index and the path cache`.
- 4.5 `filemove: report copied files as created`.

Dependents to check: `filefind-cli`, `filefind-web`, `filefind-daemon`, and the tools that match on `PathChange`.

### Phase 5: the queue host and its pipe

- 5.1 `common: add a framed pipe transport`, in two commits.
  The length framing and the pipe connect and listen helpers move out of `filefind-common/src/ipc.rs`
  and `filefind-daemon/src/ipc_server.rs` into a `cli_tools_common` module behind an `ipc` feature,
  with every test ported, and filefind then uses them from there.
- 5.2 `filemove: add the queue protocol` adds `protocol.rs`: submit, list, pause, resume, cancel, reorder, and subscribe.
  A fuzz target decodes arbitrary bytes as a request.
- 5.3 `filemove: host the queue for other processes` adds the pipe server to the library.
  The pipe name is per user and `FILEMOVE_IPC_PATH` overrides it for tests.
- 5.4 `filemove: hand jobs to a running queue` adds the hand off to the CLI,
  the `jobs`, `pause`, `resume`, and `cancel` commands, and starting the GUI when none is running.

### Phase 6: `filemove-gui`

Read `crates/AGENTS.md` and `crates/ARCHITECTURE.md` of AudioBatch before porting from its GUI.
Each ported module keeps its tests, adapted to this workspace's rules.

- 6.1 `build: add gpui-kit to the workspace` adds `gpui-kit` with its exact `gpui` and `gpui_platform` pins,
  `async-channel`, and `winresource` to the workspace dependencies,
  and ports the `/update-gpui-kit` command to `.agents/commands/` with its skill link.
- 6.2 `filemove-gui: add the crate with a themed window` adds `main.rs`, `theme.rs`, and `build.rs`,
  ported from AudioBatch, with the theme made from `cli_tools_web::palette`
  and the build details from `cli-tools-version`.
  It also adds the crate `README.md` and `AGENTS.md`.
- 6.3 `filemove-gui: host the queue and hand over second launches` starts the queue host of phase 5 in the app,
  so a second launch sends its job over the pipe and quits, and adds the dispatcher from engine threads to the UI thread.
- 6.4 `filemove-gui: add the job view model` with the row state, the formatters, and the speed history ring.
- 6.5 `filemove-gui: draw the job list` with the rows of the reference screenshot and the painted speed graph.
  It adds `control_ids.rs` and the first driven test: a submitted job shows its row and its progress.
- 6.6 `filemove-gui: control jobs from the window` adds pause, resume, stop, and the Verify and Unattended toggles.
  Driven tests click each control and check the state of the engine.
- 6.7 `filemove-gui: reorder waiting jobs` adds dragging, the move commands, and start now.
  Tests in the scheduler and driven in the window: a drop changes the start order and the "Awaiting job" texts,
  a running job cannot be moved, and the order is saved.
- 6.8 `filemove-gui: ask about conflicts and list failed files`.
- 6.9 `filemove-gui: show the file list of a job` as a gpui-kit table, with removing files from a waiting job.
- 6.10 `filemove-gui: show progress on the taskbar button`.
- 6.11 `filemove-gui: add the settings window` for the defaults, the close button behavior,
  the drive types with their slots and threads, and the Explorer integration.
- 6.12 `filemove-gui: minimize or quit from the close button` adds the `close_button` setting,
  the confirmation while transfers are in progress, the finishing view with "Quit now", and Quit in the menu.
  Driven tests: the default close minimizes and stops nothing,
  `quit` with an idle queue quits at once,
  `quit` during a transfer asks, and "no" changes nothing,
  "yes" finishes the file in flight, starts no other file, and leaves the rest of the job in the journal,
  and "Quit now" removes the staged copy and keeps the source.
- 6.13 `filemove-gui: save an image of the window` ports the `snapshot` feature.
- 6.14 `build: install the filemove GUI` checks `copy-binaries.sh` and `completions.sh` for the new binary,
  and adds the GUI checks to `xtask.toml` when the crate is outside the default members.

Manual checks with the `/run` skill, since no test covers real drives:
SSD to SSD, hard disk to NAS, two jobs to the same share, pause and resume, cancel,
killing the process during a copy and restarting it, and unplugging the network during a copy.

### Phase 7: Explorer integration

Tier 1 needs only phase 3. Tier 2 needs phase 5 and a positive result from spike 0.2.

- 7.1 `filemove: add the paste command` reads the file list and the "Preferred DropEffect" from the clipboard.
  The parsing of both formats is pure and takes bytes.
  Tests: wide and long paths, an empty list, cut and copy effects, and a fuzz target for the file list bytes.
- 7.2 `filemove: register context menu entries for the user` adds `register` and `unregister` for tier 1.
  Tests write below a temporary registry key and check that `unregister` leaves nothing behind.
- 7.3 `filemove-shell: add the shell extension crate` adds the `cdylib` with the class factory, the DLL exports,
  the panic guard around every entry point, and the Shell, COM, and Registry features of the `windows` dependency.
- 7.4 `filemove-shell: decide which drops to take` adds the decision as a pure function from the offered formats,
  the sources, the default item, and the settings to take as copy, take as move, or decline.
  Tests: a table with every decline reason, and a property test that a decline never changes the menu.
- 7.5 `filemove-shell: take over the default drop item` implements `IShellExtInit` and `IContextMenu` and the hand off.
  Tests create the object through the class factory in the test process,
  give it a data object ported from the AudioBatch file drag and a menu shaped like the one of Explorer,
  and check the default item and the job that arrives on a test pipe.
- 7.6 `filemove-shell: report a taken cut to Explorer`.
  Read the Microsoft page on shell data transfer scenarios in full first,
  since the exact values for a move the target completes itself are not confirmed.
- 7.7 `filemove: register the shell extension` extends `register` and `unregister` to tier 2,
  per user or machine wide as spike 0.2 decided, with `MayChangeDefaultMenu` and the change notification.
  The GUI settings toggle calls the same code.
- 7.8 `build: install the shell extension` adds the DLL to the install scripts, which copy only binaries today,
  and a script that restarts Explorer for development.
- 7.9 `docs: describe the Explorer integration` covers setup, the bypass key, and the limits.

Manual checks in Explorer, since no test drives it:
Ctrl+C and Ctrl+X with Ctrl+V, Shift+Insert, Paste in the context menu,
a left drag within a volume and across volumes, a drag with Ctrl and with Shift, a right drag,
a drop on a folder icon, into another tab, and on the desktop,
a zip folder and an archive tool as the source, the bypass key,
and that Explorer copies by itself again after `unregister` and while the GUI cannot start.

### Phase 8: one engine for the existing movers

A separate effort after the tool has proven itself.
`dirmove/src/mover.rs`, `filefind-cli/src/mover`, and `filefind-web/src/actions.rs` move to the shared primitives,
one crate per commit, with every existing test ported and none dropped.

### Phase 9: full verification

- Run the complete suite as in `/all-checks all`: the clippy fixes, `cargo fmt`,
  `cargo clippy --workspace --all-targets -- -Dwarnings`, `cargo test --workspace`, and `./test.sh`.
- Run the new benches and record their numbers next to the design choices they justify.
- Run `./mutants.sh --target filemove` and the diff run for the `common` and `filefind-common` changes.
- Regenerate the `README.md` usage output from `-h`.
- Repeat the manual drive checks and the Explorer checks.
- Fix every finding before calling the work done.

## Out of scope

The extra TeraCopy Pro features are not planned:
a history window, favorite folders, checksum file export, job reports, copying to several targets, ignore lists,
repeating a finished job, scripts after a job, an elevated retry, secure wiping, and copying locked files.
The entry in the Windows 11 context menu is not planned either.
A tray icon is left out for now. The app lives on the taskbar.

## Decided

| Decision | Choice |
| --- | --- |
| Name | `filemove`, with the crates `filemove`, `filemove-gui`, and `filemove-shell` |
| GUI toolkit | gpui-kit, as in the AudioBatch Rust application, with code ported from it |
| Default type of network shares | `hdd`, changed per share in the config |
| Context menu | The classic menu only |
| Close button | Minimizes by default. As a setting it quits, after asking and finishing the files in flight |
| Tray icon | Left out for now |
| Moves within a volume started in Explorer | Taken by filemove, so the index follows, at the cost of undo in Explorer |
| Index entries for copies | `PathChange::Created` is added, as phase 4 |

## Open decisions

Each has a recommendation, and none blocks phases 1 to 5.

| Decision | Recommendation | Settled by |
| --- | --- | --- |
| Registration scope of the shell extension | Per user if Explorer honors it, otherwise machine wide with one elevated step | Spike 0.2 |
| The GUI crate in the default workspace members | Keep it in, unless the build cost is too high | Spike 0.1 |
| Moving the existing tools to the engine | Later, as phase 8 | You, after phase 6 |

## Sources for the Explorer integration

- SuperCopier 2 drop handler: <https://github.com/gligli/SuperCopier2/blob/master/SC2C%2B%2B/DDShellExt.cpp>
- Ultracopier Explorer plugin:
  <https://github.com/alphaonex86/Ultracopier/tree/master/catchcopy-windows-explorer-plugin>
- Copy Handler shell extension: <https://github.com/hkneptune/CopyHandler/tree/master/src/chext>
- FastCopy shell extension, which adds menu entries only:
  <https://github.com/shirouzu/FastCopy/blob/master/src/shellext/shellext.cpp>
- A Rust COM `cdylib` loaded by Explorer in production, as a model for the class factory and the exports:
  <https://github.com/zed-industries/zed/blob/main/crates/explorer_command/src/explorer_command.rs>
- gpui-kit: <https://github.com/longbridge/gpui-kit>
- Microsoft on shell extension handlers: <https://learn.microsoft.com/en-us/windows/win32/shell/handlers>
- Microsoft on copy hooks: <https://learn.microsoft.com/en-us/windows/win32/shell/how-to-create-copy-hook-handlers>
- Microsoft on shell data transfer, for finishing a cut: <https://learn.microsoft.com/en-us/windows/win32/shell/datascenarios>
- TeraCopy command line and features: <https://support.codesector.com/en/articles/8789945-teracopy-command-line>,
  <https://support.codesector.com/en/articles/8789950-features-of-teracopy-pro>

# filefind-daemon agent notes

The `filefindd` background service that builds the index and follows file system changes.
See `crates/filefind-common/AGENTS.md` for the database, IPC protocol, and configuration,
and the root `AGENTS.md` for the general workspace rules.

## Modules

- `main.rs` - Daemon entry point and CLI argument handling
- `commands.rs` - The start, stop, status, detect, stats, and volumes commands run from the CLI
- `daemon.rs` - Core daemon logic and lifecycle
- `ipc_server.rs` - IPC server handling the client commands
- `mft.rs` - NTFS MFT reading
- `path_cache.rs` - Directory path cache keyed by MFT reference, with a sorted path index for subtree updates
- `pruner.rs` - Database pruning for stale entries
- `scanner.rs` - File scanning with MFT reads and directory walking
- `usn.rs` - USN journal monitoring
- `usn_buffer.rs` - Bounds checked readers for raw USN record buffers, shared by MFT and USN parsing
- `watcher.rs` - File system watcher for non-NTFS drives
- `watcher/pending_events.rs` - Debouncing watcher events and pairing the two halves of a rename

## MFT reading on NTFS drives

- Requires administrator privileges.
- Reads the Master File Table directly for fast initial indexing, millions of files in seconds.
- Works with both full drives and specific directories.
- Enumeration returns names without sizes, so each kept file costs one size read.
  The reads run on 8 threads once every path is resolved, since they take most of a scan.
- Enumeration returns one name per file, so a hard-linked file is indexed under only one of its paths.
  On a system drive most of `C:\Windows\System32` links into `C:\Windows\WinSxS` and is found only there.
  Media drives rarely hold hard links. A survey of about 270 000 files on media drives found none.

## USN journal on NTFS drives

- Tracks file system changes, so the daemon asks what changed since a USN instead of rescanning.
- Handles creates, deletes, renames, and modifications, including renames made by other programs.
- Also used for incremental stale entry cleanup after scans.
- A read returns as many whole records as fit in its buffer, so reading continues until the journal end.
  A poll reads at most 64 buffers so a large copy is followed over several polls,
  and the cleanup after a scan reads to the end.
- Every indexed directory resolves through the path cache or by its MFT reference in the index,
  so a record whose parent does not resolve is outside the index and needs no rescan.
  A create there is ignored, and a rename there removes what was indexed under that reference,
  which also covers POSIX deletes that first move an entry into `$Extend\$Deleted`.
- Walked folders store the MFT references of their entries on NTFS, so later records inside them resolve.

## Scan modes

- **Incremental mode**, the default, scans and upserts entries, then cleans up stale entries.
  NTFS volumes use the USN journal to find deleted and renamed files.
  When the journal no longer holds every change since the previous scan,
  because the cursor is below its first USN or the journal was recreated,
  the new scan replaces every entry of that volume instead.
  Non-NTFS volumes run the volume pruner after the scan.
- **Clean mode**, from `--force` or `force_clean_scan`,
  deletes all existing entries of a volume before inserting new ones.
  The secondary file indexes are dropped while the volumes are written and rebuilt once at the end.
  Use it for complete rebuilds.
  Clean mode is used automatically when the database is empty.
- The roots scan concurrently, and the database writes their results one at a time as they finish.
  Each root logs a "Scanned" line with its scan time when its scan finishes,
  and an "Indexed" line with its write time once its entries are in the index.

## File watcher on non-NTFS and network drives

- Falls back to the `notify` crate, which uses `ReadDirectoryChangesW` on Windows.
- Watches only the configured paths that no USN monitor covers.
  At startup, before the monitors run, configured drives among the detected local NTFS volumes are left out.
  When a USN monitor then fails to start, as without administrator rights,
  the watcher is replaced by one that also watches that drive.
  Such a drive has no journal to catch up from, so the daemon walks the configured paths once at startup.
- A share whose server rejects change notifications, such as a NAS answering with Win32 error 58,
  reports one watcher error, and its changes reach the index only through the periodic scan.
- An elevated daemon runs in its own logon session and may not reach a UNC path the user's session reaches,
  while a mapped drive letter works when `EnableLinkedConnections` is set.
- Walks the directories for the initial scan with `filefind_common::walk` on the blocking pool.
- Receives change notifications in real time, debounced before they reach the daemon.
- Renames become a single rename change when both the old and the new name are known.
  An old name without a new one within the debounce period is a delete, and a new name without an old one is a create.
- A renamed indexed directory moves its whole subtree in the index, and a deleted one removes it.

## Path types

- **Drive roots** like "C:" and "D:" use fast MFT scanning of the whole drive.
- **Local directories** like "C:\Users\Documents" use MFT scanning filtered to the path.
- **Mapped network drives** like "Z:" are walked and watched.
  A Samba share reports its file system as "NTFS" by default whatever it serves,
  so a drive Windows reports as remote never counts as NTFS.
- **UNC paths** like "\\server\share" are walked, since they have no drive letter.

## Queued changes from other tools

- Tools queue their renames, moves, and removals in the `pending_path_changes` table of the index.
- The daemon applies the queue at startup before building the path cache, and on every loop tick while not paused.
  The check is one query, so an empty queue costs nothing.
- A queued directory rename on the same drive keeps its MFT references, so the cached subtree is rebased.
  A directory moved to another drive or removed leaves the cache, and the journal reports the new copies.

## IPC server and embedded web dashboard

The server runs in a dedicated thread and talks to the main daemon loop through tokio channels.
The shared `IpcServerState` uses atomic types for daemon status,
an `RwLock<MemoryIndex>` kept synchronized with committed `filefind.redb` revisions via serialized snapshot publication
before acknowledging reads, and a revision-keyed `AnalyticsCache`
so concurrent IPC search, duplicate, volume, statistics, analytics, and directory explorer queries run in parallel
without blocking the daemon event loop.
When started with `--web` or `[web].enabled = true`,
`filefindd` also hosts `filefind-web` in-process over the same `Arc<RwLock<MemoryIndex>>`
without aborting scanning or monitoring if the configured HTTP port is already in use,
and shuts it down on daemon stop.

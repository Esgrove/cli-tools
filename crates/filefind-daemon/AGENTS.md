# filefind-daemon agent notes

The `filefindd` background service that builds the index and follows file system changes.
See `crates/filefind-common/AGENTS.md` for the database, IPC protocol, and configuration,
and the root `AGENTS.md` for the general workspace rules.

## Modules

- `main.rs` - Daemon entry point and CLI argument handling
- `change_batch.rs` - `ChangeBatch`, which writes the index changes of one poll in bounded transactions
- `commands.rs` - The start, stop, status, detect, stats, volumes, and remove commands run from the CLI
- `daemon.rs` - Core daemon logic and lifecycle
- `ipc_server.rs` - IPC server handling the client commands
- `mft.rs` - NTFS MFT reading
- `path_cache.rs` - Directory path cache keyed by MFT reference, with a sorted path index for subtree updates
- `pruner.rs` - Database pruning for stale entries
- `scan_schedule.rs` - Choosing when the running daemon scans and why, with the time as an argument
- `scanner.rs` - File scanning with MFT reads and directory walking
- `usn.rs` - USN journal monitoring
- `usn_buffer.rs` - The `UsnRecord` parser and bounds checked readers for raw USN record buffers,
  shared by MFT and USN parsing
- `watcher.rs` - File system watcher for non-NTFS drives
- `watcher/dead_watches.rs` - Watches that the operating system ended, until their paths are registered again
- `watcher/pending_events.rs` - Debouncing watcher events and pairing the two halves of a rename

## MFT reading on NTFS drives

- Requires administrator privileges.
- Reads the Master File Table directly for fast initial indexing, millions of files in seconds.
- Works with both full drives and specific directories.
- Enumeration returns names without sizes and times, so each kept file costs one read that gets all three.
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
- A monitor belongs to the volume row with the serial number of the mounted disk.
  Its bookmark and the entries of its records are read and written by that volume id, never by drive letter,
  since two disks can take turns on one letter.
  A drive that gets a monitor while walk volumes are still stored for it is scanned at startup,
  which replaces them with the volume of the drive.
- Only a drive with a volume in the index gets a monitor, at startup or after the scan that indexed it.
  Until then the watcher has its configured paths, such as a mistyped directory on a present drive.
- A drive whose journal cannot be read or applied gets one incremental recovery scan at once.
  When it fails again before a successful poll, the next scan waits for the retry interval,
  and twice as long after each further failure, up to `scan_interval_seconds`.
  No recovery scan starts while the daemon is paused.
- The monitor continues after that scan where the journal ended before it,
  since a scan of only some roots of the drive leaves the stored bookmark as it was.
- A drive whose journal fails while its volume is not mounted loses its monitor and gets no recovery scan.
  The daemon checks at the retry interval whether the drive is back,
  and starts the monitor again from the stored bookmark.

## Batched index writes

- Every `redb` commit is an fsync, so the records of one journal poll
  and the events of one watcher drain go through a `ChangeBatch`
  that writes them in one transaction instead of one per change.
- The transaction opens with the first write, so a poll that changes nothing takes no write lock and commits nothing.
- Only one write transaction can be open on the index across all processes,
  and tools that queue their changes wait for it.
  A transaction is therefore committed after 1024 changes or 100 ms, whichever comes first,
  checked between changes and before each directory read of a walk.
  `ChangeBatchLimits` holds the two limits.
- A commit advances the index revision once.
  The changes of the commit are then replayed on the in-memory index as one delta for that revision,
  with a full reload when another process committed in between.
- Lookups by path and by MFT reference go through the open transaction,
  so a record sees the changes of the records before it in the same poll.
- A change the database rejects is logged and leaves the transaction as it was,
  so the other changes of the poll still commit and the drive is marked for a recovery rescan.
- The directory path cache is updated as each record is applied, the same as with a commit per change.
- Each drive ends with a commit of its own that also stores the USN bookmark of the drive,
  so the bookmark and the changes before it are durable together.
  A drive with a failed change or a failed commit keeps its old bookmark.
- The change handlers write only through the `ChangeBatch`,
  since a direct `Database` write on the same thread would wait on the open transaction.

## Scan modes

- **Incremental mode**, the default, scans and upserts entries, then cleans up stale entries.
  NTFS volumes use the USN journal to find deleted and renamed files.
  When the journal no longer holds every change since the previous scan,
  because the cursor is below its first USN or the journal was recreated,
  the new scan replaces every entry of that volume instead.
  The recovery scans of the running daemon are incremental as well.
  Non-NTFS volumes run the volume pruner after the scan.
- **Clean mode**, from `--force` or `force_clean_scan`,
  deletes all existing entries of a volume before inserting new ones.
  The secondary file indexes are dropped while the volumes are written and rebuilt once at the end.
  Use it for complete rebuilds.
  Clean mode is used automatically when the database is empty.
- `filefindd scan` next to a running daemon only asks that daemon to scan,
  since a second scan could put back a name the daemon has renamed and move its USN bookmark backwards.
  A clean scan, or a scan of a path outside the configured ones, is refused until the daemon is stopped.
- The roots scan concurrently, and the database writes their results one at a time as they finish.
  Each root logs a "Scanned" line with its scan time when its scan finishes,
  and an "Indexed" line with its write time once its entries are in the index.

- While a configured root is unavailable, the daemon only checks at the retry interval whether it is accessible.
  A root that is back is scanned alone with `run_scan_of_roots`, and then watched or followed by its journal.
  A volume that holds other configured roots keeps their entries, its USN bookmark, and its last scan time.

## File watcher on non-NTFS and network drives

- Falls back to the `notify` crate, which uses `ReadDirectoryChangesW` on Windows.
- Watches only the configured paths that no USN monitor covers.
  At startup, before the monitors run, configured drives among the detected local NTFS volumes are left out.
  When a USN monitor then fails to start, as without administrator rights,
  the watcher is replaced by one that also watches that drive.
  Such a drive has no journal to catch up from, so the daemon walks the configured paths once at startup.
- A share whose server rejects change notifications, such as a NAS answering with Win32 error 58,
  accepts every watch and ends it at once, so its changes reach the index only through the periodic scan.
  Only its first failure is logged as a warning and requests a scan.
- A watch that dies, after an error or when its root is gone, requests a scan
  and is registered again by the next periodic or requested scan, or as soon as its root is back.
  A dead watch does not count as a root that was never registered, which is tried at the short retry interval.
  A watch that the operating system refuses at once counts as dead from the start.
  The state is in `watcher/dead_watches.rs`.
  The `notify` callback never takes a lock that is held during a call into `notify`, since that would deadlock.
  For the same reason it never waits on a full channel. It drops the event and requests a scan.
- An elevated daemon runs in its own logon session and may not reach a UNC path the user's session reaches,
  while a mapped drive letter works when `EnableLinkedConnections` is set.
- A delete event for a watched root never removes entries,
  since `notify` also reports the root as removed when its share goes away.
  It requests a scan, and the pruner decides what is missing.
- A modified or renamed path that is missing on disk counts as deleted only while its watched root and its volume exist.
  Otherwise its entries stay and a scan is requested, since the share or the drive has gone away.
- Walks the directories for the initial scan with `filefind_common::walk` on the blocking pool.
- Receives change notifications in real time, debounced before they reach the daemon.
- Renames become a single rename change when both the old and the new name are known.
  An old name without a new one within the debounce period is a delete, and a new name without an old one is a create.
- A chain of renames within the debounce period becomes one rename,
  unless another change touches its first or last name, as in a swap of two names.
- A renamed indexed directory moves its whole subtree in the index, and a deleted one removes it.
- The events of one drain are written through a `ChangeBatch`, see "Batched index writes".

## Path types

- **Drive roots** like "C:" and "D:" use fast MFT scanning of the whole drive.
- **Local directories** like "C:\Users\Documents" use MFT scanning filtered to the path.
- **Linked directories**, reached through a junction, a symbolic link, a mount point, or an 8.3 name,
  are walked and watched, since the MFT and the journal name their content by another path.
  They have a volume of their own with the path behind `link:` as its serial number,
  which the volume of their drive does not replace.
- **Mapped network drives** like "Z:" are walked and watched.
  A Samba share reports its file system as "NTFS" by default whatever it serves,
  so a drive Windows reports as remote never counts as NTFS.
- **UNC paths** like "\\server\share" are walked, since they have no drive letter.

## Queued changes from other tools

- Tools queue their renames, moves, removals, and copies in the pending change queue of the index.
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

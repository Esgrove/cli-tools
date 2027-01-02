# filefind-common agent notes

Shared library of the filefind crates.
filefind is a fast file indexing and search tool, built first for Windows.
It reads the NTFS Master File Table (MFT) directly for fast initial scans,
and follows the USN journal for incremental change detection.

The general workspace rules in the root `AGENTS.md` apply here.
The other filefind crates have their own `AGENTS.md`:
`crates/filefind-cli`, `crates/filefind-daemon`, `crates/filefind-tray`, and `crates/filefind-web`.

## Modules

- `lib.rs` - Library root, re-exports, path classification, and drive mapping helpers
- `config.rs` - User configuration file handling
  (`daemon`, `cli`, and `web` sections, with `clap` and `logging` adapters as optional Cargo features)
- `database.rs` - `redb` index database operations
- `database/duplicates.rs` - Duplicate detection grouping files by case-insensitive file stem,
  by the stem without resolution and codec tags (`DuplicateMatch::Normalized`), or by size,
  with an optional minimum size in `DuplicateOptions`
- `database/schema.rs` - Versioned `redb` index schema, tracked as `filefind_index` in `cli-tools-db`
- `database/search.rs` - Name, exact name, glob, regex, and path searches with SIMD byte scanning,
  keeping only the best `limit` matches of a name ordered search while it scans
- `database/subtree.rs` - `files_under_path`, the files below a directory read with prefix range scans
- `memory_index.rs` - Compact arena-backed in-memory index with monotonic generation tracking
- `memory_index/search.rs` - Rayon and SIMD parallel search and duplicate-grouping queries over `MemoryIndex`
- `memory_index/web_search.rs` - Filtered, sorted, paginated web search queries over `MemoryIndex`
- `memory_index/analytics.rs` - Single-pass index analytics aggregation over `MemoryIndex`,
  with a duplicate summary that groups stems by their normalized name
- `memory_index/rollup.rs` - Directory rollups and drill-down listings over `MemoryIndex`
- `web_query.rs` - Shared web filter, sorting, histogram, category, and directory explorer types
- `scope.rs` - Shared component-aware root ownership, `exclude`, `exclude_patterns`, hidden checks,
  the recycle bin and system folders that are always excluded,
  and UTF-8 path validation
- `database/write_scope.rs` - Scoped write transaction for batching index reconciliation
- `database/write_batch.rs` - `IndexWriteBatch`, which applies many index changes in one write transaction
  and records them for replay on a `MemoryIndex` after the commit
- `index_updates.rs` - `IndexUpdater`, which applies the moves, removals,
  and additions other tools report as `PathChange` with aliased-root resolution
- `index_updates/root_resolver.rs` - Mapping changed paths to the stored roots,
  touching only the drives the change is on
- `index_updates/removal_probe.rs` - Checking on disk whether a removed path exists again
- `index_queue.rs` - The pending change queue that tools fill and the daemon and the CLI drain
- `index_read.rs` - `read_default_index_files`,
  which reads the indexed files below chosen roots for tools that skip their own directory walk
- `ipc.rs` - Daemon IPC client and commands on the transport of `cli_tools_common::ipc`,
  behind the `ipc` feature (`FILEFIND_IPC_PATH` override)
- `test_support.rs` - `IndexFixture` for tests of tools that update the index, behind the `test-support` feature
- `test_support/pipe_daemon.rs` - `PipeDaemon`, a mock daemon on a Windows named pipe for tests of IPC clients
- `types.rs` - File entries, volumes, and file change events
- `walk.rs` - Parallel directory walker behind the `walk` feature, with a replaceable `DirectoryReader`,
  and `fill_file_metadata`, which reads the sizes and times of listed entries on its own thread pool
- `web_health.rs` - The `/api/health` probe of a running web dashboard and the rules for reusing it,
  behind the `web-health` feature, shared by the CLI, daemon, tray, and `filefind-web`

## Database

- `redb` (`ConcurrencyMode::MultiWriter`) stores the persistent index,
  by default in `filefind/filefind.redb` under the local data directory.
  `filefindd reset` deletes the database file.
- Every query-visible file or volume transaction advances a durable `index_revision` in metadata,
  so `MemoryIndex` snapshots and generation-keyed analytics stay aligned with persisted `redb` commits.
- Every commit is an fsync of about 7 ms, and only one write transaction is open at a time across all processes.
  `Database::begin_write_batch` returns an `IndexWriteBatch` that takes any number of inserts, deletes, moves,
  and USN bookmark updates in one transaction.
  A failed change returns its error and leaves the batch as it was, so the other changes still commit.
  The commit advances `index_revision` once, or not at all when nothing changed,
  and `CommittedIndexBatch::apply_to` replays the changes on a `MemoryIndex` that is at the revision before it.
  Reads through the batch see its uncommitted changes.
  No other write method of the same `Database` may be called on the thread that holds an open batch,
  since it would wait for the batch forever.
  `benches/change_batches.rs` measures 1000 changes at about 7 s with a commit each and about 20 ms as one batch.
- Files are keyed by their full path in a B+tree (`files`),
  enabling fast lexicographic prefix range scans for subtree deletes, rebases, and `reconcile_moved_directory`.
  A secondary multimap (`files_by_mft`) maps `(volume_id, mft_reference)` to `full_path` for USN lookups.
  A second multimap (`files_by_folded_path`) maps the Unicode lowercase `full_path` to its stored spellings,
  so `get_file_by_path_ignoring_case` is one lookup instead of a scan of `files`.
  Every writer that inserts, deletes, or moves `files` rows updates both multimaps in the same transaction.
  Directories are ordinary entries with `is_directory` set.
- Volume serial numbers identify drives, so a reconnected drive keeps its entries.
  A volume that is indexed by walking a directory has its path as the serial number, behind `path:`.
  The path of a directory whose content is stored elsewhere, as behind a junction, is behind `link:` instead.
- `upsert_volume()` retires what an online volume replaces in the same transaction.
  A volume with another serial number at the same mount point goes offline and keeps its entries.
  The walk volumes of a drive are removed with their entries once the drive has a volume with its real serial number.
- The schema version is recorded in `schema_versions` through `cli_tools_db::store`.
  Bump `INDEX_SCHEMA_VERSION` and add a migration step for every schema change.
- `delete_volume()` removes a volume, its serial mapping, and all of its entries in one transaction.
  `filefindd remove` uses it for a volume that should not be indexed, such as a folder scanned by mistake.
- `update_file_path()` updates a file's stored path after a move and clears its MFT reference.
- `reconcile_moved_file()` moves a file entry and stores the file reference it has at its new path.
  The daemon passes the reference of the journal record,
  and `IndexUpdater` reads it from disk on NTFS volumes, so later journal renames and deletes find the entry.
  `refresh_mft_references_under_path()` does the same for a moved directory subtree.
- `reconcile_moved_directory()` replaces stale destination rows,
  rebases a directory subtree (even without an indexed parent row), updates volume ownership,
  and preserves valid same-volume MFT references in one transaction.
- `MultiWriter` lets `filefindd`, `filefind`, and external tools share `filefind.redb` safely across processes.
- A clean scan drops both secondary indexes with `drop_secondary_file_indexes()` while it rewrites the volumes,
  and recreates them once with `create_secondary_file_indexes()`.
  Case-insensitive lookups scan `files` while the indexes are dropped.
  The id of the scanning process is stored with them.
  A database open rebuilds missing secondary indexes once that process is gone or an hour has passed,
  so an interrupted scan never leaves them dropped and a running one is not disturbed,
  and a database without the folded path table gets it on the next open.

## In-memory index

- `MemoryIndex` loads all volumes and file entries from `filefind.redb` into contiguous UTF-8 arenas
  (`names`, `lower_names`, `full_paths`, `lower_full_paths`) and fixed-size `CompactEntry` records.
- The load streams the rows of one read transaction straight into the arenas.
  The rows arrive in `full_path` order, so the path index is built from them without a comparison per insert.
- The path index is a sorted map from `full_path` to its entry,
  so the paths below a directory are one contiguous range and a subtree delete or rebase reads only that range.
  An exact path lookup costs a few string comparisons more than a hash lookup would.
- The maps built or probed once per entry, the MFT reference index and the stem, extension,
  and directory maps of the queries, use `foldhash` instead of the standard hasher.
- Searches and duplicate grouping scan `MemoryIndex` in parallel using `rayon` and `cli_tools_common::simd`.
- `filefindd` holds `Arc<RwLock<MemoryIndex>>`, keeping it synchronized with every persisted scan,
  USN, watcher, prune, and queued change mutation while answering concurrent IPC queries from `filefind`.

## Directory walking

- `walk_directory` reads each subdirectory on a dedicated 32 thread pool as soon as its parent has been listed,
  so a slow directory on a network share holds back nothing but its own subtree.
- Entry metadata comes from the directory listing, which on Windows needs no extra file system call per entry.
- `fill_file_metadata` reads the size and the times of each file on a dedicated pool of 8 threads by default.
  The reads of cached files contend inside the kernel, so they are fastest on 6 to 8 threads and slower on more.
- An unreadable subdirectory or entry is skipped with a warning, while an unreadable root fails the walk.

## IPC

- Named pipes on Windows (`\\.\pipe\filefind-daemon`),
  private per-user Unix domain sockets on macOS and Linux (`FILEFIND_IPC_PATH` overrides the path).
- Postcard serialized commands and responses, framed with a four byte big-endian length prefix
  (64 KiB max request, 64 MiB max response).
- Commands: stop, status, rescan, pause, resume, ping, prune, search, find duplicates,
  index stats, volumes, volume stats, index generation, web search, analytics, list directory,
  exact path lookup (`GetFileByPath`), and drain pending queue.
- The client in `ipc.rs` is used by `filefind`, the tray app, and daemon CLI subcommands.
  The server lives in `crates/filefind-daemon/src/ipc_server.rs`.
  Both use the framing, connecting, and listening of `cli_tools_common::ipc`,
  whose listener holds an exclusive lock file for the daemon lifetime on Unix.
  On Windows it creates the first pipe instance exclusively, so a second daemon fails to start.

## Configuration

User configuration is read from `~/.config/filefind.toml`,
or from the file the `FILEFIND_CONFIG` environment variable names.
`FILEFIND_DB` overrides the index database path.
`FILEFIND_LOG_DIR` overrides the log directory `~/logs/filefind` of the daemon and the tray.
Tool tests set it, and `FILEFIND_CONFIG` to a missing file, so they never touch the user's real index.
A file that cannot be read or parsed is an error in the daemon and the CLI,
and a warning that the queue and the index reads return, which then touch no index.
Only the tray falls back to the defaults.
See `filefind.toml` in the repo root for an example.
Remember to update the example config file when adding new config options.

### Daemon options

- `paths` - Drives, directories, or network paths to index
- `exclude` - Directories to exclude from indexing, `C:\Windows` and the system folders of `C:` when the key is missing
- `exclude_patterns` - Glob patterns for files to exclude
- `scan_interval_seconds` - Rescan interval for non-NTFS drives in seconds
- `log_level` - Log level: error, warn, info, debug, trace
- `verbose` - Enable verbose output
- `database_path` - Custom database file location
- `force_clean_scan` - Force clean scan mode, which deletes all entries before inserting

### CLI options

- `format` - Output format: "list", "name", "grouped", or "info"
- `max_results` - Maximum results to show (0 for unlimited)
- `color` - Enable colored output
- `case_sensitive` - Case-sensitive search by default
- `hyperlinks` - Emit OSC 8 terminal hyperlinks: "auto", "always", or "never"
- `hyperlink_scheme` - URI scheme used for hyperlinks, "file" by default

### Web options

- `enabled` - Start the embedded web dashboard automatically inside `filefindd` (false by default)
- `host` - Bind address for the HTTP server ("127.0.0.1" by default)
- `port` - TCP port for the web dashboard (7878 by default)
- `open_browser` - Open the browser when `filefind web` starts (true by default)
- `page_size` - Results per page in the web search, 1 to 500 (100 by default)
- `allow_mutations` - Allow file move and trash actions from the web UI (true by default)

## Index updates from other tools

cli-tools tools that rename, move, delete, or copy files report them as `cli_tools_common::PathChange`
and queue them with `enqueue_default` at the end of a run, printing the warnings it returns.
Queuing never creates the database and does no file system work,
so a tool finishes without waiting on the index.

- The `filefind_pending_path_changes_2` table holds the queue.
  A daemon of schema version 1 does not know the table, so it never fails on a change it cannot decode.
  Its own table is still drained, and both take batch ids from one sequence, so all batches apply in order.
  Paths are stored as absolute UTF-8 strings, grouped in batches applied in order.
  A simultaneous batch, such as the file swaps of flipdate, is applied as one unit with `apply_simultaneous_file_moves`.
- `drain_pending` applies and deletes each batch atomically in one `redb` write transaction,
  so a crash or a second drainer never applies a batch twice or loses one.
  A batch that cannot be decoded is deleted with a warning, so it never blocks the ones behind it.
- The daemon checks for queued changes on every loop tick and at startup,
  updating its directory path cache and in-memory index.
  The CLI drains the queue before direct fallback reads when the daemon is not running.
- `IndexUpdater::apply` applies a batch inside a single write session,
  keeping successful changes while recording errors for any failed ones.
- `index_updates/root_resolver.rs` maps a changed path to the stored roots.
  A path that is textually inside a root touches no root on disk.
  Otherwise only local roots and roots on the same network share as the changed path are resolved,
  once per batch, so offline mapped drives are never contacted.
- Changed paths are made absolute and lose trailing separators, except on a drive, share, or file system root.
- On Windows a changed path matches the index without regard to letter case.
  A moved entry keeps the stored spelling of its destination directories and takes only its final name from the tool,
  since subtree updates compare the stored paths exactly.
  A directory without its own entry matches through the one spelling its indexed descendants share.
- `DrainReport::directory_changes` carries applied directory changes in the stored spelling,
  which the daemon uses to rebase its directory path cache.
- `update_default_index` still applies changes directly, for library users that need the result at once.
- `redb` `MultiWriter` coordinates concurrent cross-process writers automatically.

A move or a removal only changes entries that are already indexed.
`PathChange::Created` adds or updates one entry from the size and time it carries,
when the roots and the exclude rules of the daemon include its path.
On an NTFS volume the entry also takes its file reference from disk, and is not added when the file is gone.
A move out of the configured `paths` removes the entries, and a change the daemon already applied changes nothing.
A removal looks its indexed path up on disk and is skipped when a file or directory of the same kind exists there again,
since the daemon may have indexed the new one already.
A path that cannot be checked is removed, and a volume that does not answer is asked only once per drain.
The old children of a directory that was created again stay until the next scan.

## Reading files from the index

Tools such as dupefind can take their candidate files from the index instead of walking slow network shares.

- `Database::files_under_path` returns the files strictly below a root, without directories,
  from prefix range scans of `files` in one read transaction.
  Matches stop at component boundaries, so `/data/a` never matches `/data/ab`.
  A Windows-style root matches regardless of letter case and separator style.
  Its stored spelling comes from its own entry, from the mount point of the volume it is the root of,
  or from the folded path index, and Unix roots compare exactly.
- `read_default_index_files` loads the filefind config and reads the index it names with `read_index_files_with_config`.
  It fails when the database does not exist and never creates it,
  and drains the pending queue first, the same way the CLI does.
  `IndexedFiles` holds the files, each listed once even when roots overlap,
  the directories the caller walks itself, which are the roots outside every indexed volume,
  on an offline volume, or excluded by the daemon, and the excluded directories below the covered roots,
  and the warnings of the drain.
  With no roots it returns every file of every online volume.
  An excluded directory is only reported when an `exclude` rule names it by its absolute path.
  Files that `exclude_patterns`, wildcard rules, and rules that match a name leave out are missing without a notice,
  since listing them takes a directory walk.
- Its tests set `FILEFIND_DB` and `FILEFIND_CONFIG` for a child run of the test binary,
  since the environment of the test process cannot change without unsafe code.

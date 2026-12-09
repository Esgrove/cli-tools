# filefind-common agent notes

Shared library of the filefind crates.
filefind is a fast file indexing and search tool, built first for Windows.
It reads the NTFS Master File Table (MFT) directly for fast initial scans,
and follows the USN journal for incremental change detection.

The general workspace rules in the root `AGENTS.md` apply here.
The other filefind crates have their own `AGENTS.md`:
`crates/filefind-cli`, `crates/filefind-daemon`, and `crates/filefind-tray`.

## Modules

- `lib.rs` - Library root, re-exports, path classification, and drive mapping helpers
- `config.rs` - User configuration file handling (`clap` and `logging` adapters are optional Cargo features)
- `database.rs` - `SQLite` index database operations
- `database/duplicates.rs` - Duplicate detection grouping files by case-insensitive file stem
- `database/schema.rs` - Versioned index schema, migrated as the `filefind_index` component of `cli-tools-db`
- `database/search.rs` - Name, exact name, glob, regex, and path searches
- `scope.rs` - Shared component-aware root ownership, `exclude`, `exclude_patterns`, hidden checks,
  the recycle bin and system folders that are always excluded,
  and UTF-8 path validation
- `database/write_scope.rs` - Write transaction that nests as a savepoint inside an open transaction
- `index_updates.rs` - `IndexUpdater`, which applies the moves
  and removals other tools report as `PathChange` with aliased-root resolution
- `index_updates/root_resolver.rs` - Mapping changed paths to the stored roots,
  touching only the drives the change is on
- `index_queue.rs` - The pending change queue that tools fill and the daemon and the CLI drain
- `ipc.rs` - Daemon IPC client and protocol, behind the `ipc` feature (`FILEFIND_IPC_PATH` override)
- `test_support.rs` - `IndexFixture` for tests of tools that update the index, behind the `test-support` feature
- `types.rs` - File entries, volumes, and file change events
- `walk.rs` - Parallel directory walker behind the `walk` feature, with a replaceable `DirectoryReader`

## Database

- `SQLite` stores the index, by default in `filefind/filefind.db` under the local data directory.
- Files are keyed by their full path, with a unique index on `full_path` and a case-insensitive index on `name`.
  Directories are ordinary rows with `is_directory` set.
- Volume serial numbers identify drives, so a reconnected drive keeps its entries.
- The schema version is recorded in `schema_migrations` through `cli_tools_db::sqlite::migrate_component`.
  Bump `INDEX_SCHEMA_VERSION` and add a migration step for every schema change.
- `update_file_path()` updates a file's stored path after a move and clears its MFT reference.
- `reconcile_moved_file()` moves a file entry and stores the file reference it has at its new path.
  The daemon passes the reference of the journal record,
  and `IndexUpdater` reads it from disk on NTFS volumes, so later journal renames and deletes find the entry.
  `refresh_mft_references_under_path()` does the same for a moved directory subtree.
- `reconcile_moved_directory()` replaces stale destination rows,
  rebases a directory subtree (even without an indexed parent row), updates volume ownership,
  and preserves valid same-volume MFT references in one transaction.
- The CLI and the daemon open the database directly. WAL mode lets the CLI write while the daemon runs.
- Every connection gets a 512 MB page cache, which fills only as pages are used.
  Scan writes into the seven file indexes run about four times faster than with a cache that keeps evicting them.
- A clean scan drops the secondary file indexes with `drop_secondary_file_indexes()` while it rewrites the volumes,
  and recreates them once with `create_secondary_file_indexes()`.
  Every database open creates missing secondary indexes, so an interrupted scan never leaves them dropped.

## Directory walking

- `walk_directory` reads each subdirectory on a dedicated 32 thread pool as soon as its parent has been listed,
  so a slow directory on a network share holds back nothing but its own subtree.
- Entry metadata comes from the directory listing, which on Windows needs no extra file system call per entry.
- An unreadable subdirectory or entry is skipped with a warning, while an unreadable root fails the walk.

## IPC

- Named pipes on Windows (`\\.\pipe\filefind-daemon`),
  private per-user Unix domain sockets on macOS and Linux (`FILEFIND_IPC_PATH` overrides the path).
- Postcard serialized commands and responses, framed with a two byte length prefix.
- Commands: stop, status, rescan, pause, resume, ping, and prune.
- The client in `ipc.rs` is used by the tray app and daemon CLI subcommands.
  The server lives in `crates/filefind-daemon/src/ipc_server.rs`
  and holds an exclusive lock file for the daemon lifetime on Unix.
  On Windows it creates the first pipe instance exclusively, so a second daemon fails to start.

## Configuration

User configuration is read from `~/.config/filefind.toml`,
or from the file the `FILEFIND_CONFIG` environment variable names.
`FILEFIND_DB` overrides the index database path.
Tool tests set it, and `FILEFIND_CONFIG` to a missing file, so they never touch the user's real index.
See `filefind.toml` in the repo root for an example.
Remember to update the example config file when adding new config options.

### Daemon options

- `paths` - Drives, directories, or network paths to index
- `exclude` - Directories to exclude from indexing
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

## Index updates from other tools

cli-tools tools that rename, move, or delete files report them as `cli_tools_common::PathChange`
and queue them with `enqueue_default` at the end of a run, printing the warnings it returns.
Queuing never creates the database and does no file system work,
so a tool finishes without waiting on the index.

- The `pending_path_changes` table of schema version 2 holds the queue.
  Paths are stored as absolute UTF-8 strings, grouped in batches applied in order.
  A simultaneous batch, such as the file swaps of flipdate, is applied as one unit with `apply_simultaneous_file_moves`.
- `drain_pending` applies and deletes each batch in one immediate transaction,
  so a crash or a second drainer never applies a batch twice or loses one.
- The daemon checks for queued changes on every loop tick and at startup, and moves its directory path cache along.
  The CLI drains the queue before every command, so searches see the changes when the daemon is not running.
- `IndexUpdater::apply` runs a batch in one transaction with a savepoint per change,
  so a failed change keeps the changes before and after it.
- `index_updates/root_resolver.rs` maps a changed path to the stored roots.
  A path that is textually inside a root touches no root on disk.
  Otherwise only local roots and roots on the same network share as the changed path are resolved,
  once per batch, so offline mapped drives are never contacted.
- `update_default_index` still applies changes directly, for library users that need the result at once.
- The database opens with a 30 second busy timeout, so a tool queuing while the daemon writes waits instead of failing.

The updater only moves and removes entries that are already indexed and never adds new ones,
since the daemon's exclude rules decide what belongs in the index.
A move out of the configured `paths` removes the entries, and a change the daemon already applied changes nothing.

# filefind-common

Shared library for the filefind file indexing and search system.

This crate provides common functionality used by all filefind crates and by sibling tools that update an existing index:

- **Configuration** (`config`): User configuration file handling (`~/.config/filefind.toml`, `FILEFIND_CONFIG`, `FILEFIND_DB`)
- **Database** (`database`): `redb` (`MultiWriter`) index database operations and versioned schema via `cli-tools-db`
- **In-memory index** (`memory_index`): Compact arena-backed parallel search index using `rayon` and SIMD
- **Scope** (`scope`): Shared component-aware root ownership,
  `exclude` and `exclude_patterns` rules, hidden-entry checks, and UTF-8 path validation
- **External index updates** (`index_updates`):
  `IndexUpdater` and `update_default_index` applying `cli_tools_common::PathChange` batches with symlink-alias resolution
- **Queued index updates** (`index_queue`):
  `enqueue_default` stores a tool's changes in the index database without waiting,
  and `drain_pending` applies them, which the daemon and the CLI do
- **IPC** (`ipc`, behind the `ipc` feature):
  Daemon IPC client and 4-byte framed postcard protocol (Windows named pipes and Unix domain sockets)
- **Types** (`types`): Common data structures (`FileEntry`, `IndexedVolume`, `VolumeType`, `FileChangeEvent`)
- **Test support** (`test_support`, behind the `test-support` feature):
  `IndexFixture` for seeding single-root and multi-root test indexes

## Cargo features

`legacy-sqlite-import` is enabled by default for one-time read-only migration of existing `filefind.db` files.
All other optional adapters are off by default so index-only consumers avoid extra dependencies:

- `legacy-sqlite-import` (default): Enables one-time read-only import from a sibling legacy `filefind.db`
- `clap`: Derives `clap::ValueEnum` on `HyperlinkMode` and `LogLevel`
- `ipc`: Enables `postcard` serialization and the daemon IPC protocol and client
- `logging`: Enables `tracing_subscriber::filter::LevelFilter` conversions on `LogLevel`
- `test-support`: Enables `IndexFixture` for integration tests

## Crates using `filefind-common`

- [`filefind-cli`](../filefind-cli): Command-line search interface (`features = ["clap", "ipc"]`)
- [`filefind-daemon`](../filefind-daemon): Background indexing service (`features = ["clap", "ipc", "logging"]`)
- [`filefind-tray`](../filefind-tray): System tray and macOS menu bar application (`features = ["clap", "ipc", "logging"]`)
- External cli-tools binaries (`dirmove`, `dots`, `dupefind`, `flipdate`, `qtorrent`, `rxrename`, `vconvert`, `vres`):
  Default minimal features

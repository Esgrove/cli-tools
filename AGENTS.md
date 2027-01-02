# Agent instructions

## Project Overview

This is a Rust workspace containing multiple CLI utility tools.
Each tool is its own crate under `crates/` with a package name prefixed by `cli-tools-`.
The filefind file indexer is the exception,
with its five `filefind-*` crates keeping their own names and binaries.
Shared helpers live in the `cli-tools-common`, `cli-tools-db`, `cli-tools-media`, `cli-tools-serato`,
`cli-tools-version`, and `cli-tools-web` library crates.
Tools with reusable logic expose it as a library from the same crate,
so other projects can depend on just that crate and extend it.
Such a crate puts the dependencies only its binary uses behind a default `cli` feature,
lists it under `required-features` for the binary and the tests that run it,
and a library user turns it off with `default-features = false`.

## Planning

When Plan Mode is active or when creating or adjusting an implementation plan,
read and follow `.agents/skills/plan-workflow/SKILL.md`.

## Agent Commands and Rules

Reusable command prompts live in [`.agents/commands/`](.agents/commands/)
and scoped rules live in [`.agents/rules/`](.agents/rules/).
`.claude/commands`, `.cursor/commands`, and `.opencode/commands` link to `.agents/commands/`.
`.agents/skills/<name>/SKILL.md` links to `.agents/commands/<name>.md` for agents that discover slash commands as skills.
`.claude/rules` links to `.agents/rules/`,
the `.mdc` files in `.cursor/rules/` link to its files because Cursor reads only `.mdc` rules there,
and `opencode.json` loads them as opencode instructions.
`CLAUDE.md` is a symlink to `AGENTS.md` in every directory that has one.
Edit only the canonical files in `.agents/` and `AGENTS.md`.

- `/all-checks [all|<crate>] [check-only] [coverage] [bench]` runs the applicable verification suite
  and fixes found issues by default. Add `check-only` to report without applying fixes.
- `/code-review [all|<crate>] [changes|base=<ref>] [focus]` reviews current project code without editing.
- `/guidelines-review [all|<crate>] [changes|path] [check-only]` applies small,
  behavior-preserving organization and style fixes.
- `/optimize-performance [all|<crate>] [changes|path] [check-only] [focus]` profiles hot paths,
  evaluates algorithmic, allocation, `Cow`, and `fearless_simd` opportunities,
  and applies benchmark-backed performance and code-quality improvements.
- `/plan-workflow [goal or plan to adjust]` creates
  or adjusts an implementation plan with commit, test, guideline, and verification steps.
- `/update-deps [dependency|all] [version] [check-only]` updates dependencies
  and adapts the code to their release notes.
- `/update-gpui-kit [version] [check-only]` updates gpui-kit with its `gpui` pins,
  and adapts the filemove window to the release notes.
- `/commit` splits completed work into logical commits using
  [`.agents/rules/commit-messages.md`](.agents/rules/commit-messages.md).

Scopes default to `all` and accept a crate directory name under `crates/`, such as `slb` or `common`.

## Build and Test Commands

After making code changes, always run:

```shell
cargo clippy --fix --allow-dirty --workspace
cargo clippy --fix --allow-dirty --workspace --tests
cargo fmt
cargo clippy --workspace --all-targets -- -Dwarnings
cargo test --workspace
```

Keep Python helpers in standalone `.py` files (for example under `scripts/`),
never as inline Python inside shell scripts, so ruff and ty check them automatically.
After changing the Python scripts, run the ruff and ty versions locked in `uv.lock` from the repository root:

```shell
uv run --frozen ruff format
uv run --frozen ruff check --fix
uv run --frozen ty check
```

After changing web TypeScript or CSS sources under `crates/web/`, `crates/visaparse/web/`, or `crates/filefind-web/web/`,
run the Bun formatter, linter, typechecker, tests, and bundle build from the shared workspace root.
They need Bun 1.5.0 or newer for the built-in `bun fmt` and `bun lint`, configured in `crates/web/bunfig.toml`:

```shell
bun run --cwd crates/web format
bun run --cwd crates/web verify
bun run --cwd crates/web build
```

### Other commands

```shell
# Build all binaries
cargo build --workspace

# Build a specific binary
cargo build --bin <name>

# Run a specific binary
cargo run --bin <name> -- [args]

# Format code
cargo fmt

# Run tests with standard cargo test (faster)
cargo test --workspace

# Run tests for a single crate
cargo test -p cli-tools-<name>

# Run the tests of a single crate with the workspace feature set.
# A -p build enables only the features that crate selects in the shared crates,
# so cargo compiles another copy of them and of everything above them, and keeps every copy in target/.
# The workspace commands share one set of builds, so prefer this form for repeated runs.
cargo nextest run --workspace -E 'package(cli-tools-<name>)'

# Run tests with nextest (slower, better output)
cargo nextest run --workspace

# Run tests with coverage report (text output)
cargo llvm-cov nextest --workspace

# Run formatting, the item order check, clippy, all tests, and every fuzz target in parallel with the xtask test group,
# see ./test.sh -h
./test.sh

# List the tasks of every group in priority order, or of only the install group
cargo run --bin xtask -- list
cargo run --bin xtask -- list install

# Build every binary in one release build and install it with the xtask install group
./install.sh

# Format, apply clippy fixes, format again, build, and test with the built-in xtask check group
cargo run --bin xtask -- check

# Bump the workspace patch version, or minor with -n and major with -m, and update the lock files.
# Add -c to commit the Cargo.toml and Cargo.lock changes.
cargo run --bin xtask -- bump -c

# Upgrade every dependency including incompatible versions, update the lock files, and run the checks and tests.
# With -c the Cargo.toml and Cargo.lock changes are committed once everything passes.
# The upgrade needs cargo upgrade from cargo-edit, which setup-dev.sh installs.
cargo run --bin xtask -- update -c

# Run the property tests with more generated cases
PROPTEST_CASES=20000 cargo test --workspace property

# Run the Serato parser tests under Miri, installing nightly Miri first with -i
./miri.sh

# Fuzz one target with the nightly toolchain
cd fuzz && cargo +nightly fuzz run --no-include-main-msvc slb_format -- -max_total_time=300

# Run mutation testing on uncommitted changes relative to HEAD, or on a named target preset
./mutants.sh --diff
./mutants.sh --target common
cargo run --bin xtask -- mutants

# Build with debug symbols for a profiler, since the release profile carries none
cargo build --profile profiling --bin <name>

# Capture a CPU profile and print a text hotspot summary (prefers samply, falls back to xctrace on macOS)
./profile.sh -i 5 -f <name> -- [args]

# Profile on macOS with the Time Profiler directly, then demangle Rust symbols with: xcrun llvm-cxxfilt
xctrace record --template 'Time Profiler' --output target/<name>.trace --launch -- target/profiling/<name> [args]

# Compare end-to-end CLI runtime with hyperfine (isolate user config and indexes)
hyperfine --warmup 3 --min-runs 10 'target/bench-before/<name> [args]' 'target/release/<name> [args]'

# Inspect generated NEON or AVX2 assembly for a single function with cargo-show-asm
cargo asm -p cli-tools-common --lib <symbol_filter>

# Run all benchmarks
cargo bench

# Run a specific benchmark suite
cargo bench --bench change_batches
cargo bench --bench clean
cargo bench --bench copy
cargo bench --bench date
cargo bench --bench dir_move
cargo bench --bench dupe_find
cargo bench --bench format
cargo bench --bench formatting
cargo bench --bench index_updates
cargo bench --bench io
cargo bench --bench lib
cargo bench --bench locks
cargo bench --bench resolution
cargo bench --bench rsorder
cargo bench --bench semantic_line_breaks
cargo bench --bench serato
cargo bench --bench simd
cargo bench --bench statement_rows
cargo bench --bench subtitle_matching
cargo bench --bench transfer

# Run benchmarks matching a filter pattern.
# Criterion arguments need --bench, since the library test harnesses reject them.
cargo bench --workspace --bench '*' -- "normalize_stem"

# Quick benchmark run (fewer iterations, faster feedback)
cargo bench --workspace --bench '*' -- --quick

# Save a baseline before a change and compare against it after
cargo bench --workspace --bench '*' -- --save-baseline before
cargo bench --workspace --bench '*' -- --baseline before
```

### Required tools

Update the Rust toolchains and install the cargo tools (including `cargo-show-asm` and `samply` on macOS),
the nightly toolchain, slb, the git hooks, and on macOS the missing Homebrew tools such as `hyperfine`, `jq`, `shfmt`,
and `shellcheck` with:

```shell
./setup-dev.sh
```

## Benchmarks

Benchmarks use [Criterion.rs](https://github.com/criterion-rs/criterion.rs) for statistically rigorous microbenchmarking.
Benchmark files live in the `benches/` directory of the crate they measure.

The core algorithmic functions benchmarked for `dirmove`
and `dupefind` live in the library part of those crates
(`crates/dirmove/src/` and `crates/dupefind/src/`)
so that benchmarks can import them directly without duplicating code.

### Benchmark structure

- `crates/common/benches/copy.rs` - Copying one 1 GiB file with buffered copies,
  the reader and writer pipeline, and `CopyFile2`,
  and a tree of 5000 small files
- `crates/common/benches/date.rs` - Date parsing and reordering
- `crates/common/benches/lib.rs` - Shared utility functions
- `crates/common/benches/simd.rs` - SIMD byte scanning kernels against the scalar code they replace,
  from token to file length, precomputed `ByteSet` against per-call sets, bitmap walks, and the newline index
- `crates/db/benches/locks.rs` - Locking a move batch with one lock store call per file against one batch call
- `crates/dirmove/benches/dir_move.rs` - Prefix grouping, file matching, contiguity checks,
  destination labels for groups of real files, and matching and grouping 500 and 5000 generated files
- `crates/dupefind/benches/dupe_find.rs` - Stem normalization, duplicate grouping, regex matching,
  and the full matcher on 1000 and 10000 generated files
- `crates/dots/benches/format.rs` - Dot-rename formatting pipeline
- `crates/filefind-common/benches/change_batches.rs` - Applying 1000 generated creates, renames,
  and deletes to a file-backed index of 100 000 entries with one commit per change and as one write batch
- `crates/filefind-common/benches/database.rs` - Index inserts, searches, and duplicate grouping in memory,
  loading the in-memory index from the database, its subtree deletes, subtree rebases, and exact path lookups,
  and clean and incremental scan writes of 100 000 entries to a file-backed index
- `crates/filefind-common/benches/index_updates.rs` - Applying 1000 generated renames of unindexed
  and indexed files inside one of ten configured roots, some of them missing like offline drives,
  1000 files that a copy created, and 100 renames that miss an index of 100 000 other entries
- `crates/filefind-common/benches/scope.rs` - Index scope root, exclusion, and glob checks on generated paths
- `crates/filefind-common/benches/walk.rs` - Directory walks of generated trees,
  locally and with a per-directory delay that models a network share,
  including a tree with one slow directory at every depth,
  and reading the sizes and times of 10 000 files on one thread and on the default size thread count
- `crates/filefind-web/benches/analytics.rs` - Single-pass `MemoryIndex` analytics aggregation,
  directory rollup drilldown, and filtered paginated search on 100 000 generated entries
- `crates/filemove/benches/transfer.rs` - Whole jobs of 5000 small files with 1 to 16 threads,
  500 of them with a delay per file that models a network share,
  and four 256 MiB files without verification, hashed, and hashed without overlap
- `crates/media/benches/resolution.rs` - Resolution labeling and regex matching
- `crates/rsorder/benches/rsorder.rs` - Checking every Rust source of this repository,
  and fixing a generated file with its items in reverse order
- `crates/track-rename/benches/formatting.rs` - Artist, title, album, genre, and file name formatting
- `crates/track-rename/benches/io.rs` - Tag reading and writing, audio file collection, the state database,
  and reading and formatting a generated library
- `crates/track-rename/benches/serato.rs` - Serato tag parsing and crate file encoding
- `crates/slb/benches/semantic_line_breaks.rs` - Prose tokenizing, boundary detection, paragraph reflow,
  comment scanning, whole file checking and formatting, and checking every source of this repository
- `crates/vconvert/benches/subtitle_matching.rs` - Movie subtitle scoring,
  and matching 500 generated subtitles to 5000 generated videos in 100 directories
- `crates/visaparse/benches/statement_rows.rs` - Parsing statement rows with repeated and distinct merchants,
  and the individual merchant normalization and category lookups
- `crates/xtask/benches/clean.rs` - Parallel multi-repository `xtask clean` target discovery
  and bulk directory scanning across `Whole`, `Children`, and `Files` granularities

### SIMD benchmarks

`crates/common/src/simd.rs` uses the compile-time SIMD level when the target already has AVX2 or NEON,
and detects the best level once per process otherwise.
`./simd-bench.sh` runs the benchmarks that go through the kernels and writes a summary table to `target/`.
See `docs/simd.md` for the evaluation and its results.

### Adding new benchmarks

When extracting algorithmic code from a binary for benchmarking,
move the pure functions and types to the library part of the tool's crate
and have the binary import them from there.
Do not duplicate code in benchmark files.

## Project Structure

The root `Cargo.toml` is a virtual workspace that holds the shared package metadata,
dependency versions, lints, and profiles.
Every crate uses `workspace = true` for these.
A crate with both a library and a binary keeps the library in `src/lib.rs`
and the binary in `src/bin/<name>/main.rs`.
A binary only crate keeps its binary in `src/main.rs`.

- `crates/common/` → `cli-tools-common` - Shared helpers used by every tool:
    - `lib.rs` - The shared regular expressions and the re-exports
    - `config_path.rs` - The user config file path, and detecting a test run of this workspace
    - `prompt.rs` - Yes or no questions on the terminal
    - `print.rs` - Coloured print functions and their macros like `print_error!`
    - `batch_rename.rs` - Planning and renaming a batch of files with chains, swaps, and a rollback
    - `drive.rs` - Network drive detection, free disk space queries, and offline mount checks
    - `physical_drive.rs` - The physical disks or the share behind a path, and their bus and seek penalty
    - `desktop.rs` - Opening a path or a URL with its default application, and revealing a path in the file manager
    - `paths.rs` - Resolving, normalizing, and skipping paths, unique names, display strings, relative paths,
      and the trash
    - `utils.rs` - Shared text helpers, glob to regex, name filters and directory walks, file name checks,
      and finding and detaching programs
    - `file_handling.rs` - Same file detection, collision aware and case only renames,
      batch target reservations, atomic file writes, recursive directory copy,
      and cross device moves that report copy progress in `file_handling/progress_copy.rs`,
      staged copies in `file_handling/staged_copy.rs` that a caller verifies before publishing them,
      staged outputs of external programs in `file_handling/staged_file.rs`,
      the times and attributes of directories in `file_handling/directory_metadata.rs`,
      alternate data streams and Windows attributes in `file_handling/windows_metadata.rs`,
      `PathChange` records of completed moves, removals, and additions, and the NTFS file reference of a path
    - `diff.rs` - Coloured diff rendering (`color_diff` and `show_diff` for renames, `diff_lines` for files)
    - `date.rs` - Date parsing and formatting utilities
    - `unix_time.rs` - System times as signed Unix seconds and nanoseconds
    - `name_normalization.rs` - Resolution and codec tag removal and dot prefix stripping,
      the duplicate name keys that dupefind and filefind share
    - `simd.rs` - SIMD byte scanning kernels on `fearless_simd`, precomputed `ByteSet` classes, and `ByteBitmap`
    - The `completion` feature adds `completion.rs` with shell completion generation,
      so library crates that take no command line arguments avoid clap
    - The `diff` feature adds `diff.rs`, so crates that do not render diffs avoid the `difference` dependency
    - The `ipc` feature adds `ipc.rs` with length-prefixed messages between local processes,
      connecting with a timeout in `ipc/client.rs`,
      and an exclusive listener on a named pipe or a Unix socket in `ipc/server.rs`
    - The `transfer` feature adds `file_handling/pipelined_copy.rs`,
      which copies large files with overlapping reads and writes past the file cache,
      and `power.rs`, which keeps the computer awake during a long job
    - The `test-support` feature adds `test_support.rs` with `TempTree`,
      which builds nested temporary trees and snapshots them for tests,
      `isolated_command`, which runs a tool apart from the user's config and databases,
      and `fake_tool` for external programs
- `crates/db/` → `cli-tools-db` - Shared `redb` database and concurrency primitives:
    - `store.rs` - Unified `cli-tools.redb` opener (`ConcurrencyMode::MultiWriter`),
      per-component schema versions, and `PostcardValue` typed table wrapper
    - `handle.rs` - `DatabaseHandle`, an open database with read-write or read-only access
    - `polling_backend.rs` - The storage backend of every database on Windows,
      which polls for file locks because a waiting lock request blocks all reads of the same file handle
    - `locks.rs` - Cross-tool `active_locks` lease store with background heartbeats and PID liveness checks,
      and batch acquisition of independent lock groups in one transaction
- `crates/media/` → `cli-tools-media` - Media helpers:
    - `resolution.rs` - Video resolution parsing and labelling
    - `video_info.rs` - Video metadata from ffprobe
    - `file_hash.rs` - File hashing
    - `scan_cache.rs` - `redb` cache for directory scan results, behind the `scan-cache` feature,
      with the lookup and parallel probe of uncached files in `scan_cache/probe.rs`
- `crates/serato/` → `cli-tools-serato` - Parsers for the Serato DJ tags stored as `GEOB` frames in audio files,
  covering the analysis version, autotags, beatgrid, markers, and the waveform overview with its palette colours.
  It prints nothing and works on raw frame bytes, so any tag library can feed it.
  AudioBatch pins it by git revision, fuzzes it with the corpus shared with its C++ parser,
  and keeps the C++ parser to the same bounds and frame selection rules,
  so a change in behavior here needs the matching change in AudioBatch.
- `crates/version/` → `cli-tools-version` - Build metadata of the binaries:
    - `build.rs` - Records the git commit and branch, the UTC build time, and the rustc version,
      rerunning only when the checked out commit changes. Values that cannot be read are empty strings.
    - `lib.rs` - `VERSION_INFO`, which every binary passes to clap as `version`,
      and `build_details()`, the multi-line form for user interfaces such as the filefind tray About window.
      Only binaries depend on it, behind the `cli` feature in crates that also have a library, except xtask,
      whose clap types live in its library.
- `crates/web/` → `cli-tools-web` - Shared zero-dependency web theme, SVG chart helpers, and Bun workspace root:
    - `lib.rs` - Embedded `THEME_CSS` (`assets/theme.css`) and `theme_bootstrap_script()` for zero-flash light/dark mode
    - `charts.rs` - Shared SVG chart primitives
      (`SERIES_COLORS`, XML escaping, horizontal/vertical bar charts, and donut charts)
      used by `visaparse` and `filefind-web`
    - `palette.rs` - `LIGHT_PALETTE` and `DARK_PALETTE`, the base color tokens as `RgbColor` values for terminal UIs,
      with tests that parse `theme/src/tokens.css` so the constants cannot drift from it
    - `theme/` - `@cli-tools/web-theme` CSS tokens and TypeScript helpers shared by `crates/visaparse/web/`
      and `crates/filefind-web/web/`
- `crates/dirmove/` → `dirmove` - Move files to matching directories.
  The binary holds the CLI arguments and subcommands, the run config, prompts, printing, progress bars,
  and the directory name database.
  The library reads no CLI arguments and prints nothing, reporting progress through observer traits instead.
  The library modules:
    - `roots.rs` - Input and output roots, root resolution, and display paths
    - `name_filter.rs` - Ignored prefix, ignored group name, and unwanted directory rules
    - `scanner.rs` - Scan options and collecting input files and directories and the candidate destination directories
    - `matcher.rs` - Matching files and directories to destination directories, and custom mappings
    - `candidates.rs` - File name parts and the prefix candidates that file names share
    - `grouping.rs` - Grouping options and grouping files by shared name prefixes for create mode
    - `prefix_index.rs` - Sorted prefix index used to find prefix candidates
    - `unpack.rs` - Deleting unwanted directories and unpacking configured directory names,
      reported to an `UnpackObserver`
    - `merge.rs` - Merging directory contents and finding prefixed directory merge pairs,
      reported to a `MergeObserver`
    - `mover.rs` - Reliable file moves with copy verification, reported to a `MoveObserver`
    - `types.rs` - The destination directory information shared by scanning and matching
    - `utils.rs` - Name normalization and filtering
- `crates/dots/` → `dots` - Rename files to use dot formatting. The library holds formatting and renaming.
- `crates/track-rename/` → `cli-tools-track-rename` - Format the artist and title tags of MP3, AIFF, FLAC, and M4A files
  and rename the files to match, with the `trackrename`, `trackprint`, and `crateprint` binaries.
  The binaries hold the CLI arguments, the run config, the statistics,
  and the `TrackRenamer` run in `src/bin/trackrename/`.
  The library modules:
    - `formatting.rs` - Artist, title, album, and file name normalization rules
    - `genre.rs` - Genre normalization with lookup tables
    - `tags.rs` - ID3, Vorbis comment, and MP4 tag reading and writing through lofty
    - `id3_frames.rs` - Reading an `ID3v2` tag one frame at a time, so a malformed frame affects only itself
    - `id3_repair.rs` - Repairing or removing `ID3v2` date and volume frames whose content is clearly wrong
    - `id3_write.rs` - Placing an encoded `ID3v2` tag in an MP3 or AIFF file without lofty's file writers
    - `substitutions.rs` - Ordered literal and regex replacement rules found with one Aho-Corasick or `RegexSet` scan
    - `track.rs` - The track of one audio file and its file operations
    - `state.rs` - State of the processed files in the shared `cli-tools.redb`,
      so unchanged files are skipped on the next run
    - `serato/` - Serato tag printing with the drawn waveform overview, and `.crate` file reading and writing
    - `output.rs` and `utils.rs` - Rename diffs, divider lines, track collection, and file name parsing
- `crates/dupefind/` → `dupefind` - Find duplicate files. The library holds grouping and content hashing,
  and re-exports the name normalization of `cli-tools-common`.
- `crates/filemove/` → `filemove` - Copy and move files in parallel with verification.
  The binary holds the CLI arguments, the conflict prompt, the progress bars, the drive list,
  and the hand off of a job to the queue of a running window.
  The library prints nothing, reporting progress through the `TransferObserver` trait. The library modules:
    - `config.rs` - The `[filemove]` user config section, shared by every front end
    - `config_file.rs` - Saving changed settings without touching the rest of the config file
    - `explorer.rs` - Registering the context menu entries and the shell extension in Explorer
    - `file_list.rs` - Parsing the file lists that other programs offer on the clipboard and in a drag
    - `clipboard.rs` - Reading the files on the Windows clipboard
    - `job.rs` - The transfer job, its state, and the results of its files
    - `options.rs` - Verification modes, conflict policies, and the options of a job
    - `planner.rs` - Walking the sources and planning one item per directory and file
    - `conflict.rs` - Deciding what happens to a file whose target exists, and numbered names
    - `transfer.rs` - Locking, copying or renaming, verifying, and publishing one file
    - `retry.rs` - Trying a file again after a transient error
    - `control.rs` - Pausing, draining, and cancelling a running job
    - `pipeline.rs` - Running a whole job on worker threads
    - `pipeline/directories.rs` - Renaming, creating, and removing the directories of a job
    - `observer.rs` - The `TransferObserver` trait, its events, and the progress counters of a job
    - `drives.rs` - Drive types from the config and detection, and the limits of each type
    - `scheduler.rs` - Deciding which waiting jobs may start
    - `journal.rs` - The queue and the file results in `cli-tools.redb`, so jobs continue after a crash
    - `protocol.rs` - The requests that other processes send to the queue, and its answers
    - `queue.rs` - The `JobQueue` of one process, with its commands and the threads that run the jobs
    - `queue/cleanup.rs` - Cleaning up after a crash when the job is stopped or removed
    - `queue/job_files.rs` - The started files of a job and their states
    - `queue/job_message.rs` - The latest problem of a whole job, a warning or an error
    - `queue/journal_writer.rs` - The thread that stores the changes of the queue
    - `queue/run_observer.rs` - What the queue does with the events and the questions of a running job
    - `host.rs` - The pipe server that takes requests of other processes for the queue
    - `client.rs` - Sending jobs and commands to the process that owns the queue
    - `index_sync.rs` - Collecting index changes in batches while a job runs
    - The `test-support` feature adds `test_support.rs` with file operations that tests can hold and fail
- `crates/filemove-gui/` → `filemove-gui` - The window of filemove with its job queue, built on gpui-kit.
  It has its own `AGENTS.md` with its architecture notes.
- `crates/filemove-shell/` → `filemove_shell.dll` - The drop handler
  that hands the pastes and drops of Explorer to `filemove-gui`.
  It runs inside Explorer, so it does no file work and catches every panic.
    - `decision.rs` - Which drops are taken
    - `handler.rs` - The COM object that Explorer asks, and starting the window program
    - `data_object.rs` - The formats of a data object, and reporting a move that was taken
- `crates/slb/` → `slb` - Check and format prose with semantic line breaks. The library modules:
    - `options.rs` - Rule set and the options controlling checking and formatting
    - `paragraph.rs` - Hard break markers and the paragraph built from prose lines
    - `violation.rs` - Violation categories and the records the checker reports
    - `file_kind.rs` - File kind detection and the comment syntax each kind uses
    - `formatter.rs` - The check and fix pipeline, the public entry points
    - `tokenizer.rs` - Splitting a prose line into words and unbreakable atoms
    - `token.rs` - Prose token kind and the token built from one line
    - `boundaries.rs` - Sentence and clause boundary ranking, bracket and emphasis nesting
    - `rank.rs` - Break candidate ranking used to choose where a line breaks
    - `line_breaks.rs` - Break point planning and the cost model
    - `list_runs.rs` - Suppressing breaks inside single word list runs
    - `rewording.rs` - Segment building, semicolon and dash rewording
    - `reflow.rs` - Paragraph reflow, the entry point the formatter calls per paragraph
    - `comments.rs` - Comment block and trailing comment extraction
    - `docstrings.rs` - Python docstring parsing and quote placement
    - `scanner.rs` - String aware line scanner
    - `regex_literals.rs` - Regex literal versus division detection
    - `string_syntax.rs` - Per language string and comment syntax table
    - `markdown.rs` - Markdown aware paragraph splitting
    - `looks_like_code.rs` - Heuristic that treats a content line as source code
    - `line_ranges.rs` - Line selection ranges used to scope checking and fixing
    - `project_config.rs` - Line width discovery from project config files
    - `test_helpers.rs` - Shared builders for the prose unit tests
- `crates/xtask/` → `xtask` - Parallel task runner driven by an `xtask.toml` task file.
  The library holds the `Runner` builder that projects extend with Rust builtins,
  and the built-in Rust preset with the `check`, `bump`, and `update` groups that every Rust project gets without a task file.
  See `crates/xtask/README.md` for the module layout.
- `crates/rsbump/` → `rsbump` - Bump Rust projects to the local toolchain version,
  pin `rust` Docker images to match, and optionally upgrade, clean, verify, and commit.
  The binary holds the CLI arguments, the run config,
  the live progress of the running projects, and printing the reports.
  The library modules:
    - `discovery.rs` - Finding projects, workspace member manifests, and Dockerfiles
    - `manifest.rs` - Rust versions, the local toolchain version, and the `rust-version` edit
    - `dockerfile.rs` - Pinning `rust` images in Dockerfiles
    - `registry.rs` - Docker Hub digest lookup
    - `project.rs` - The per-project steps, recorded as report entries, and processing projects in parallel
- `crates/rsorder/` → `rsorder` - Check and fix the order of items in Rust source files.
  The order follows the rule in `.agents/rules/code-organization.md`.
  The binary holds the CLI arguments, the run config, the file walk, and printing.
  The library modules:
    - `source.rs` - Parsing with `syn`, byte offsets of spans, and checked slicing
    - `rank.rs` - Rank classes of items and impl members, and the item labels
    - `layout.rs` - The ordered regions of a file and their units with sort keys
    - `check.rs` - Finding items that come after an item they should precede
    - `fix.rs` - Rewriting regions into order, and the safety checks on the result
    - `violation.rs` - The violation records the checker reports
- `crates/qtorrent/` → `qtorrent` - Add torrents to qBittorrent with automatic file renaming, show torrent stats.
  The binary holds the CLI arguments, the user config, the interactive add workflow with its prompts,
  moving and trashing torrent files, the info subcommand, and all printing.
  The library modules:
    - `qbittorrent.rs` - qBittorrent `WebUI` API client and its response types
    - `connection.rs` - Connection settings and opening an authenticated session
    - `torrent.rs` - Bencode torrent parsing, info hash, and file filtering
    - `utils.rs` - Parsed torrent info, name formatting helpers, and the downloaded directory helpers
    - `naming.rs` - Naming options and the `NameSuggester` for suggested, internal, and custom names
    - `tags.rs` - Default tags and the prefix and path tag overwrite rules
    - `collector.rs` - Collecting torrent files from the input paths with include and exclude globs
    - `add.rs` - Parsing torrents, finding existing ones, and the `TorrentAdder`, reported to an `AddObserver`
    - `add/file_updates.rs` - Dots renaming the files of an added torrent and skipping excluded files
    - `statistics.rs` - Torrent status classification, sorting, and per status counts and sizes
    - `stats.rs` - Outcome counters of one add run
- `crates/vconvert/` → `vconvert` - Convert video files to HEVC in an MP4 container.
  The binary holds the CLI arguments, the user config, the database commands, the run log,
  and the reporter that prints the progress events.
  The library runs no CLI parsing and prints nothing, reporting progress through the `ConvertObserver` trait.
  The binary's own dependencies are behind the default `cli` feature.
  The library modules:
    - `options.rs` - Run options, sort order, known video extensions, and movie mode languages
    - `observer.rs` - The `ConvertObserver` trait and the data its progress events carry
    - `convert.rs` - `VideoConvert`, running a scan or the pending database files through the processing plan
    - `convert/discovery.rs` - Gathering the input files
    - `convert/subtitles.rs` - Finding subtitle sidecars and matching them to videos
    - `convert/analysis.rs` - Classifying files from the scan cache and with ffprobe
    - `convert/duplicates.rs` - Deleting sources whose converted output already exists
    - `convert/renames.rs` - Renaming files to carry their codec label
    - `convert/plan.rs` - The remuxes, subtitle muxes, and conversions of one run, and the file count limit
    - `convert/operations.rs` - The per-file ffmpeg remux, subtitle mux, and conversion with their fallbacks
    - `convert/file_disposal.rs` - Deleting or trashing replaced files and removing partial outputs
    - `classification.rs` - Deciding whether a file is skipped, renamed, remuxed, muxed, or converted
    - `ffmpeg.rs` - Building and running ffmpeg and ffprobe commands, and validating outputs
    - `database.rs` - `redb` storage for pending files, next to the shared scan cache
    - `bitrate_limit.rs` - Minimum bitrate tiers by resolution and framerate
    - `types.rs` - Video metadata, processable files, skip reasons, and processing results
    - `stats.rs` - Analysis and run statistics
    - `helpers.rs` - Output path, duration, and disk space helpers
- `crates/visaparse/` → `visaparse` - Parse Finvoice XML credit card statements,
  store them incrementally in `cli-tools.redb`, compute multi-year spending statistics,
  and export CSV, Excel workbooks with embedded charts, and offline interactive HTML reports.
  The binary holds the CLI arguments, user config loading, subcommands (`import`, `report`, `stats`, `status`),
  and `terminal.rs` for hairline Unicode tables, sparklines, and horizontal bar charts.
  The binary's own dependencies are behind the default `cli` feature.
  The library modules:
    - `types.rs` - Domain types, signed integer-cent parsing and formatting, date filters, and reconciliation warnings
    - `rules.rs` - Built-in and configurable merchant normalization, DJ prefixes, and spending category rules
    - `xml.rs` - Finvoice XML decoding and extraction of transaction lines and statement metadata
    - `parse.rs` - XML file discovery, transaction parsing, year-transition resolution, and reconciliation checks
    - `database.rs` - Incremental `redb` statement and item persistence in `cli-tools.redb` with BLAKE3 deduplication
    - `stats.rs` - Multi-year statistics engine
      (purchases vs refunds, percentiles, monthly/yearly/weekday, merchants, categories, recurring)
    - `export.rs` - CSV and five-sheet Excel workbook writers with native charts
    - `html_report.rs` - Self-contained offline HTML report rendered in Rust with `askama`
      (`templates/report.html`) and inline SVG chart builders (`html_report/charts.rs`),
      paired with a lightweight TypeScript interaction island in `crates/visaparse/web/`
      (checked with `bun fmt` and `bun lint`)
- filefind, a Windows first file indexer with fast search, in five crates.
  Each crate has its own `AGENTS.md` with its architecture notes.
- `crates/filefind-common/` → `filefind-common` - Library shared by the filefind crates
  and by the tools that update the index:
  - `config.rs` - The `filefind.toml` user config with the daemon, CLI, and web sections,
    plus optional `clap` and `logging` adapters
  - `database.rs` - `redb` index database with volumes,
    files keyed by full path, MFT secondary index, and atomic `reconcile_moved_directory`
  - `memory_index.rs` - Compact arena-backed in-memory file index with monotonic generation tracking,
    Rayon and SIMD parallel search, filtered paginated search, directory rollups, and single-pass analytics
  - `web_query.rs` - Shared web filter, analytics, histogram, and directory explorer types
  - `scope.rs` - Shared component-aware root ownership,
    `exclude` and `exclude_patterns` rules, hidden checks, and UTF-8 validation
  - `index_updates.rs` - `IndexUpdater` applying the moves
    and removals tools report as `PathChange` in one transaction,
    resolving aliased roots only on the drives a change touches
  - `index_queue.rs` - The pending change queue in the index database,
    which tools fill and the daemon and the CLI drain
  - `ipc.rs` - Daemon IPC client and 4-byte framed protocol (control and index/web queries),
    behind the `ipc` feature (overridable with `FILEFIND_IPC_PATH`)
  - `types.rs` - File entries, volumes, and file change events
  - `walk.rs` - Parallel directory walker for roots without a readable MFT,
    and the parallel reader of the file sizes and times of MFT scans, behind the `walk` feature
  - `web_health.rs` - Probing a running web dashboard and deciding whether it can be reused,
    behind the `web-health` feature
    - `crates/filefind-cli/` → `filefind` - Search the index, find duplicates, move matching files,
      and launch the local web dashboard (`filefind web`)
    - `crates/filefind-daemon/` → `filefindd` - Background indexer using NTFS MFT reads, the USN journal,
      a file system watcher for other drives, and optional embedded `filefind-web` hosting (`-w` / `[web].enabled`).
      Its tests replay sanitized real NTFS data from `tests/fixtures`,
      which the uv managed Python scripts in `tests/fixtures/capture` capture read-only and build
    - `crates/filefind-tray/` → `filefind-tray` - System tray application that controls the daemon
      and opens the local web UI
    - `crates/filefind-web/` → `filefind-web` - Local Axum HTTP/SSE web dashboard library for index overview,
      filtered search, directory exploration, filetype analytics, and CSRF-protected daemon and file actions
- Binary only crates:
    - `crates/div/` → `div` - Print divider comments
    - `crates/flipdate/` → `flipdate` - Flip dates in filenames
    - `crates/rxrename/` → `rxrename` - Remove a trailing "_1" from file names
    - `crates/thumbs/` → `thumbs` - Create video thumbnail sheets
    - `crates/vres/` → `vres` - Add video resolution to file names
    - `crates/vstats/` → `vstats` - Collect and print video file statistics
    - `crates/vtag/` → `vtag` - Create git version tags for a project (Rust, C++, Python)

Tools that rename, move, delete, or trash files record each completed change as a `cli_tools_common::PathChange`
and queue them once per run with `filefind_common::enqueue_default`, printing the warnings it returns.
Queuing is one insert into the index database, so a tool never waits on the index.
The filefind daemon applies the queued changes within about a second,
and the filefind CLI applies them before it searches, so the index follows the tools without a rescan.
`update_default_index` still applies changes directly, for library users that need the result at once.
Libraries only report the changes, for example through their observer events, and the binaries apply them.

Give each crate a short `README.md`.
Add a new tool as a new crate under `crates/`,
and only depend on the workspace crates and dependencies it actually uses,
so a project that pulls in one tool does not build the others.

## Code organization

Keep `use` imports at the top of each file or module, never inside functions.
Order items within a Rust file or module as follows:

1. Module-level constants and statics.
2. Structs (public before private).
3. Enums (public before private).
4. Trait implementations and inherent `impl` blocks, in the order their types are defined.
5. Public functions.
6. Private functions.
7. The `#[cfg(test)]` module.

Within an inherent `impl` block, put associated constants and types first, then constructors and factories:
`new`, `new_*`, `default`, `from_*`, associated functions whose return type holds `Self`,
such as `Self`, `Result<Self>`, `Option<Self>`, `Arc<Self>`, or `(Self, Receiver)`,
and builder-style `with_*` methods that return `Self`, also inside a `Result`.
Order the remaining methods by visibility first, then by receiver:

1. Public instance methods.
2. Public associated functions (no `self` receiver).
3. Private instance methods.
4. Private associated functions.

`.agents/rules/code-organization.md` defines where the remaining item kinds go
and which items keep their written order.

### File size

- Around 1000 lines of non-test code is a signal to inspect whether a file mixes separate concerns,
  not a hard limit or permission for arbitrary splits or tiny single-helper files.
  Going over 1000 lines is fine when most of the file is test code.
- When splitting, split along the concerns the file has grown into, one file per concern,
  and give each new file its own `//!` documentation naming that concern.
- Extract helper and unrelated parts instead of growing one file.
  A helper that is not specific to the tool belongs in a shared library crate
  such as `crates/common/src/utils.rs` or `crates/common/src/diff.rs`, never inside a binary.
- Keep an item's visibility as narrow as it can be.
  A helper that only crosses into a sibling module of the same parent is `pub(super)`, not `pub`.

## Code Style and Conventions

- Uses Rust 2024 edition
- Clippy is configured with pedantic and nursery lints enabled
- Do not use plain unwrap in non-test code. Use proper error handling, or `.expect()` in constants.
  Tests may use `unwrap()`.
  Use `.expect()` in a test only when its message adds real diagnostic value without making the test much longer.
- Use `anyhow` for error handling with `Result<T>` return types
- Use `clap` with derive macros for CLI argument parsing
- Every CLI argument must provide both a short and a long option
- Use `colored` crate for terminal output coloring
- Common helper functions and macros like `print_error!`
  and `print_yellow!` are defined in `crates/common/src/print.rs`
- Use descriptive variable and function names. No single character variables.
- Prefer full names over abbreviations. For example: `directories` instead of `dirs`.
- Prefer small structs with descriptive named fields over tuples in struct fields, return types,
  parameters, and collections, unless the tuple is genuinely trivial or immediately obvious
  (such as a `(start, end)` range or a standard `(key, value)` pair).
- Create docstrings for structs and functions.
- Avoid trailing comments.

### Performance targets

- The tools run on Apple Silicon (M1 and newer) and on x86-64 Windows with AVX2 as the minimum.
  SIMD code targets NEON and AVX2.
  Code that does not compile on a machine without NEON or AVX2 is acceptable.
- Memory use is not an optimization goal. Assume 32 GB or more of system memory.
  Using hundreds of megabytes, or even one or two gigabytes, is fine when it gives a noticeable speedup.
  Prefer precomputed tables, indexes, and buffers over recomputing values.
- Back every optimization with a benchmark that shows the gain, and keep the benchmark.

### Comments and documentation formatting

Every Rust source file must start with module-level `//!` documentation.
Briefly describe the module's purpose, its main contents, and what it implements.
Always add this documentation when creating a new Rust source file.

Use semantic line breaks for comments, docstrings, and documentation.
Start a new line at sentence boundaries or natural clause boundaries.
Target about 120 characters per line, but prefer a clean sentence break over a strict width.
Avoid dashes and semicolons in prose.
Use commas and periods to separate ideas.
Quote literal user input values, for example "y", "yes", "n", "no", and "s".
Do not wrap prose by splitting a sentence at an arbitrary point in the middle.

## Testing

- Cover happy paths, edge cases, and nested directory trees.
  Build trees with `cli_tools_common::test_support::TempTree`,
  from the `test-support` feature of `cli-tools-common` enabled as a dev-dependency.
- Property tests use `proptest`. Put them in `tests/<crate>_property_tests.rs`,
  or in a root-level `test_*_properties` module when they need private items.
  Turn every shrunk failure into an example unit test in the owning module.
- Fuzz targets live in `fuzz/fuzz_targets/`, a separate nightly workspace. See `fuzz/README.md`.
- Mutation testing uses `cargo-mutants` configured in `.cargo/mutants.toml`,
  with `./mutants.sh` and the opt-in `xtask` groups (`mutants`, `mutants-core`, `mutants-all`)
  running diff checks or the high-value pure-logic target presets (`common`, `media`, `dupefind`, `dots`, `rsorder`,
  `vconvert`, `filefind-common`, `filefind-daemon`, `filemove`, `dirmove`, `serato`, `track-rename`,
  `slb`).
  Its `exclude_re` list skips equivalent mutants, each scoped to its file with a comment saying why no test can catch it.
- `./miri.sh` and the opt-in `xtask miri` group run the unit tests of the Serato tag parsers under Miri.
  Tests that would take hours under Miri, such as the property tests, carry `#[cfg_attr(miri, ignore = "...")]`.
- Tests of tools that update the filefind index set `FILEFIND_DB` and `FILEFIND_CONFIG` for every binary run,
  since Windows ignores `HOME` for the config and data directories.
  Use `filefind_common::test_support::IndexFixture` to seed an index and check it afterwards,
  and skip the index in code that runs in process under `cfg(test)`.
  `IndexFixture::indexed_paths` applies the queued changes first,
  and `pending_change_count` shows that a run queued its changes.
- Tests that start `filefindd` set `FILEFIND_LOG_DIR` to a temporary directory,
  since a daemon without a terminal logs to a file below the home directory.
- CLI tests start the binary with `cli_tools_common::test_support::isolated_command`,
  which points the config, the shared database, and the filefind index at a temporary home directory,
  and check the run with `assert_success`, `stdout`, and `stderr` from the same module.
- CLI tests set `CLI_TOOLS_CONFIG` for every binary run, to an empty string or a temporary config file,
  since Windows ignores `HOME` and the binary would otherwise read the user's `cli-tools.toml`.
- CLI tests of `filemove` set `FILEMOVE_IPC_PATH` to a pipe
  or socket of their own and `FILEMOVE_GUI` to an empty string,
  since a run would otherwise hand its job to the user's window or start one.
- CLI tests of the track-rename binaries set `CLI_TOOLS_SERATO_SUBCRATES` for every binary run,
  to a directory inside the temporary home or to an empty string, which turns the Serato directory off,
  since Windows ignores `HOME` and a run would otherwise write the user's `Duplicates.crate`.
- A track-rename formatting addition or fix adds its reproducing cases with realistic names,
  in the test data tables of `crates/track-rename/tests/test_formatting.rs`.
  Check that each expected value is the correct result, not only the current output.
- CLI tests fake `ffprobe`, `ffmpeg`, and other external tools with `cli_tools_common::test_support::fake_tool`.
  The fake tool directory goes on `PATH` for the binary run.
  On Windows the script runs in Git Bash, so a pattern matching a path separator accepts both "/" and "\".
- FAT and exFAT behave differently on Windows: file IDs change when a file is renamed, and there are no hard links.
  The tests for this run only when `CLI_TOOLS_TEST_FAT_VOLUME` names the root of such a volume, for example "E:\".
  They work inside a uniquely named directory or file that they create on the volume and remove again.
- A path on a mapped network drive on Windows canonicalizes to its share path, so input paths keep the drive form.
  The tests for this run only when `CLI_TOOLS_TEST_NETWORK_PATH` names an existing directory on such a drive,
  for example "Z:\", and they only read it.
- Unit tests must not write to the terminal, since the test harness only captures the `print!` family of macros.
  Code that unit tests reach writes to a caller supplied `io::Write` or uses the `print!` macros,
  hides progress bars under `cfg(test)`, and does not let child processes inherit stdio.
  A test that checks output captures it into a buffer, or runs the binary with `Command::output()`.
- **NEVER use nested modules inside test modules** - all test modules must be separate root-level `#[cfg(test)]` modules
- Do NOT wrap test modules in a single parent `mod tests` module
- When a split leaves several files sharing test helpers,
  put the helpers in a `#[cfg(test)]` gated module declared from `mod.rs`,
  which is still a root-level `#[cfg(test)]` module.
  See `crates/slb/src/test_helpers.rs`.

### Test module structure example

```rust
#[cfg(test)]
mod test_prefix_extraction {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn extracts_three_parts() { ... }
}

#[cfg(test)]
mod test_filtering {
    use super::*;

    #[test]
    fn removes_year() { ... }
}
```

## Git Commands

**NEVER run destructive git commands** including but not limited to:

- `git checkout -- <file>` (discards working directory changes)
- `git restore --staged <file>` (unstages changes)
- `git restore <file>` (discards changes)
- `git reset --hard`
- `git clean`
- `git stash drop`

These commands can permanently destroy uncommitted work.
If you need to undo changes, ask the user to do it manually.

## Documentation

When changing CLI arguments or adding new binaries, update the usage output in `README.md`.
Use the short `-h` flag to get concise output and replace the `.exe` suffix with the plain binary name:

```shell
cargo run --bin <name> -- -h
```

## Configuration

User configuration is read from `~/.config/cli-tools.toml` with sections for each binary.
See `cli-tools.toml` in the repo root for an example.
Remember to update the example config file when adding new config options or binaries.
filefind reads its own `~/.config/filefind.toml` with `[daemon]` and `[cli]` sections.
See `filefind.toml` in the repo root for an example.

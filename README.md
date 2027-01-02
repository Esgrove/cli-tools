# cli-tools

Various CLI helper tools in one Rust workspace.
Each tool is its own crate under [`crates/`](./crates) that produces a separate binary.
Shared helpers live in the [`cli-tools-common`](./crates/common), [`cli-tools-db`](./crates/db),
[`cli-tools-media`](./crates/media), and [`cli-tools-version`](./crates/version) library crates.
[`cli-tools-serato`](./crates/serato) parses the Serato DJ tags of audio files
for track-rename and [AudioBatch](https://github.com/Esgrove/AudioBatch).

```shell
./build.sh
./install.sh
```

`./install.sh` and `./test.sh` run the `install`
and `test` task groups of [`xtask.toml`](./xtask.toml) with the [`xtask`](#xtask) runner from this repository,
so independent steps run in parallel.

The `bump` and `update` groups maintain the workspace.
`bump` is the built-in Rust bump of `xtask`, which edits the manifests itself,
and `update` upgrades the dependencies with `cargo upgrade` from [cargo-edit](https://github.com/killercup/cargo-edit),
which `./setup-dev.sh` installs.
`-c, --commit` commits their Cargo.toml and Cargo.lock changes once every step passes.

```shell
# Bump the patch version, or the minor version with -n and the major version with -m, and update the lock files
cargo run --bin xtask -- bump -c
# Upgrade all dependencies including incompatible versions, update the lock files, then check, lint, and test
cargo run --bin xtask -- update -c
```

Install a single tool straight from GitHub by its package name:

```shell
cargo install --locked --git https://github.com/Esgrove/cli-tools cli-tools-slb
```

### Performance

The tools target Apple Silicon (M1 and newer) and x86-64 with AVX2 as the minimum,
and their SIMD code uses NEON and AVX2.
Memory use is not an optimization goal: the tools assume 32 GB or more of system memory
and freely trade hundreds of megabytes for speed.
See [`docs/simd.md`](./docs/simd.md) for the SIMD design and measurements.

### Using a tool as a library

Tools with reusable logic also expose it as a library,
so another project can depend on just that crate without building the rest of the workspace:

```toml
[dependencies]
cli-tools-slb = { git = "https://github.com/Esgrove/cli-tools" }
```

A crate whose binary has dependencies of its own puts them behind a default `cli` feature.
Turn it off to build only the library:

```toml
[dependencies]
cli-tools-dirmove = { git = "https://github.com/Esgrove/cli-tools", default-features = false }
```

| Crate                                     | Binary     | Library contents                                           |
| ----------------------------------------- | ---------- | ---------------------------------------------------------- |
| [`cli-tools-common`](./crates/common)     |            | Path, formatting, printing, config, and completion helpers |
| [`cli-tools-db`](./crates/db)             |            | Shared `redb` database, schema versions, and active locks  |
| [`cli-tools-media`](./crates/media)       |            | Resolution parsing, video metadata, hashing, scan cache    |
| [`cli-tools-version`](./crates/version)   |            | Version, git commit, branch, build time, and rustc version |
| [`cli-tools-dirmove`](./crates/dirmove)   | `dirmove`  | Scanning, matching, prefix grouping, unpacking, merging    |
| [`cli-tools-dots`](./crates/dots)         | `dots`     | Dot formatting and renaming                                |
| [`cli-tools-dupefind`](./crates/dupefind) | `dupefind` | Name normalization and duplicate grouping                  |
| [`cli-tools-filemove`](./crates/filemove) | `filemove` | Parallel verified transfers, drive types, and a job queue  |
| [`cli-tools-qtorrent`](./crates/qtorrent) | `qtorrent` | Torrent parsing, naming, tagging, and the qBittorrent API  |
| [`cli-tools-rsbump`](./crates/rsbump)     | `rsbump`   | Rust version bumps for manifests and Dockerfiles           |
| [`cli-tools-rsorder`](./crates/rsorder)   | `rsorder`  | Rust item order checking and fixing                        |
| [`cli-tools-slb`](./crates/slb)           | `slb`      | Semantic line break checking and formatting                |
| [`cli-tools-vconvert`](./crates/vconvert) | `vconvert` | Video analysis, conversion runs, and the pending database  |
| [`cli-tools-xtask`](./crates/xtask)       | `xtask`    | Parallel task runner with project specific builtins        |

## Configuration

The CLI binaries can be configured with a user config file in addition to the CLI arguments.
The config file goes to `~/.config/cli-tools.toml`,
and has separate sections for each binary.

An example config [cli-tools.toml](./cli-tools.toml) is provided in the repo root.

## Shell Completions

All binaries support shell completion generation via the `completion` subcommand.
The install script automatically detects the platform and installs completions for the appropriate shells:

- **Windows**: Bash and PowerShell
- **macOS**: Zsh
- **Linux**: Zsh and Bash

The binary list is read from the workspace crate manifests automatically.

### Install completions

```shell
./completions.sh
```

### Generate manually for a single binary

```shell
# Print completion script to stdout
dots completion bash
dots completion zsh

# Install completion script to the shell's completion directory
dots completion zsh -I
dots completion powershell -I
```

## Div

```console
Print divider comment with centered text

Usage: div [OPTIONS] [TEXT]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [TEXT]...  Optional divider texts

Options:
  -l, --length <LENGTH>   Divider length in number of characters [default: 120]
  -c, --char <CHARACTER>  Divider character to use [default: %]
  -a, --align             Align multiple divider texts to same start position
  -v, --verbose           Print verbose output
  -h, --help              Print help
  -V, --version           Print version
```

## Dirmove

```console
Move files to directories based on name

Usage: dirmove [OPTIONS] [PATH]... [COMMAND]

Commands:
  completion  Generate shell completion script
  database    Inspect or manage directory names stored in the database [alias: db]
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]...  Optional input directories or files

Options:
  -O, --output <OUTPUT>           Optional output directory, defaults to the input directory
  -a, --auto                      Auto-confirm all prompts without asking
  -c, --create                    Create directories for files with matching prefixes
  -D, --debug                     Print debug information
  -f, --force                     Overwrite existing files and unpack without asking
  -F, --files-only                Only match input files, do not offer directory merges
  -n, --include <INCLUDE>         Include files that match the given pattern
  -e, --exclude <EXCLUDE>         Exclude files that match the given pattern
  -i, --ignore <IGNORE>           Ignore prefix when matching filenames
  -I, --ignore-group <GROUP>      Group name to ignore
  -P, --ignore-group-part <PART>  Ignore groups with a name part equal to this, ignoring case
  -o, --override <OVERRIDE>       Override prefix to use for directory names
  -u, --unpack <NAME>             Directory name to "unpack" by moving its contents to the parent directory
  -M, --map <MAPPING>             Name to directory mapping pair (pattern:dirname)
  -g, --group <COUNT>             Minimum number of matching files needed to create a group
  -m, --min-chars <CHARS>         Minimum character count for prefixes to be valid group names
  -p, --print                     Only print changes without moving files
  -r, --recurse                   Recurse into subdirectories
  -v, --verbose                   Print verbose output
  -h, --help                      Print help
  -V, --version                   Print version
```

## Dots

```console
Rename files to use dot formatting

Usage: dots [OPTIONS] [PATH] [COMMAND]

Commands:
  prefix      Prefix files with a name or parent directory name
  suffix      Suffix files with a name or parent directory name
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or file

Options:
  -c, --case                                Convert casing
  -D, --debug                               Enable debug prints
  -d, --directory                           Rename directories
  -f, --force                               Overwrite existing files
  -n, --include <INCLUDE>                   Include files that match the given pattern
  -e, --exclude <EXCLUDE>                   Exclude files that match the given pattern
  -i, --increment                           Increment conflicting file name with running index
  -p, --print                               Only print changes without renaming files
  -r, --recurse                             Recurse into subdirectories
  -x, --prefix <PREFIX>                     Append prefix to the start
  -b, --prefix-dir                          Prefix files with directory name
  -B, --prefix-dir-start                    Force prefix name to the start
  -R, --prefix-dir-recursive                Prefix subdirectory files with their directory name
  -j, --suffix-dir                          Suffix files with directory name
  -J, --suffix-dir-recursive                Suffix subdirectory files with their directory name
  -u, --suffix <SUFFIX>                     Append suffix to the end
  -s, --substitute <PATTERN> <REPLACEMENT>  Substitute pattern with replacement in filenames
  -m, --random                              Remove random strings
  -z, --remove <PATTERN>                    Remove pattern from filenames
  -g, --regex <PATTERN> <REPLACEMENT>       Substitute regex pattern with replacement in filenames
  -y, --year                                Assume year is last in short dates
  -v, --verbose                             Print verbose output
  -h, --help                                Print help
  -V, --version                             Print version
```

## Dupefind

Find duplicate video files based on identifier patterns,
and detect files with the same name but different resolutions, codecs, or file extensions.

```console
Find duplicate video files based on identifier patterns

Usage: dupefind [OPTIONS] [PATHS]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATHS]...  Input directories to search

Options:
  -g, --pattern <PATTERN>      Identifier patterns to search for (regex)
  -e, --extension <EXTENSION>  File extensions to include (overrides extensions from config when specified)
  -m, --move                   Move every duplicate except the best file of each group to a "Duplicates" directory
  -i, --ignore <IGNORE>        Ignore prefix when matching filenames
  -H, --hash                   Compare file contents using BLAKE3 hashes
  -O, --hash-only              Group duplicates exclusively by exact BLAKE3 content hash (ignores filename/pattern matches)
  -C, --no-cache               Skip the shared scan and hash caches
  -X, --clean-cache            Remove stale entries from the shared scan and hash caches
  -p, --print                  Only print changes without moving files
  -r, --recurse                Recurse into subdirectories
  -d, --default                Use default paths from config file
  -I, --index                  Read the files from the filefind index instead of scanning, all indexed volumes without paths
  -v, --verbose                Print verbose output
  -D, --debug                  Print debug output (extensions, patterns, etc.)
  -h, --help                   Print help
  -V, --version                Print version
```

## Filefind

Fast file indexing and search, built first for Windows with directory walking and native watching on macOS and Linux.
On Windows, the `filefindd` daemon indexes NTFS drives by reading the Master File Table directly
and follows changes through the USN journal, with directory walking and a file watcher for other drives.
On macOS and Linux,
`filefindd` indexes explicit absolute directories configured in `~/.config/filefind.toml` using directory walking
and native file system watchers (FSEvents on macOS, inotify on Linux).
The `filefind` CLI searches the index,
`filefind web` (or `filefindd start --web`) serves an interactive local web dashboard with live stats,
directory exploration, filetype analytics, and filtered search,
and `filefind-tray` controls the daemon and opens the web UI from the system tray or macOS menu bar.
The dashboard is meant for a computer with one user.
Its token and its `Host` and `Origin` checks protect against websites in a browser,
and not against programs that run on the computer.
The dashboard inside the daemon trashes and moves files with the rights of the daemon,
which are administrator rights when the tray started it.
On a computer with several users or with programs that are not trusted,
leave `[web] enabled` off and use `filefind web`, which runs with the rights of the user who starts it.
Configuration is read from `~/.config/filefind.toml`, see [`filefind.toml`](./filefind.toml) for an example.
See [`docs/filefind.md`](./docs/filefind.md) for the full documentation and platform setup.

The tools that rename, move, or delete files,
dirmove, dots, dupefind, filemove, flipdate, qtorrent, rxrename, trackrename, vconvert, and vres,
queue their changes for an existing filefind index after each run, and exit without waiting for it.
The daemon applies the queued changes within about a second, and the `filefind` CLI applies them before it searches.
Moves on network drives and other drives without the USN journal show up in searches right away,
instead of after the next rescan.

dirmove, dupefind, filefind, filemove, thumbs, vconvert, and vres lock the files they work on in the shared database,
so two of them never change the same file at the same time.
dots, flipdate, qtorrent, rxrename, and trackrename take no locks,
so do not run them on files that another tool is moving or converting.

```console
Search the filefind index from the command line and move matching files

Usage: filefind [OPTIONS] [PATTERNS]... [COMMAND]

Commands:
  stats       Show index statistics
  volumes     List all indexed volumes
  duplicates  Find duplicate files (same name ignoring extension and case by default)
  web         Launch the local web dashboard
  completion  Generate shell completion scripts
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATTERNS]...  Search patterns (supports glob patterns like *.txt)

Options:
  -a, --all              Match all patterns (logical AND)
  -r, --regex            Use regex pattern for search
  -c, --case             Case-sensitive search
  -d, --drive <DRIVE>    Search only in specific drives. Accepts: "C", "C:", or "C:\"
  -f, --files            Only show files
  -D, --dirs             Only show directories
  -m, --move <DIR>       Move all matching files to the specified directory
  -F, --force            Force overwrite existing files at the move destination
  -n, --limit <COUNT>    Maximum number of files to show per directory [default: 20]
  -o, --output <OUTPUT>  Output format [possible values: list, name, grouped, info]
  -l, --list             List output (shortcut for --output list)
  -N, --name             Name-only output (shortcut for --output name)
  -s, --sort <SORT>      Sort results by this field [possible values: name, size]
  -L, --links <MODE>     Emit clickable terminal hyperlinks for result paths [possible values: auto, always, never]
  -i, --info             Info output with file sizes (shortcut for --output info)
  -v, --verbose          Print verbose output
  -e, --exact            Exact pattern matches only
  -h, --help             Print help (see more with '--help')
  -V, --version          Print version
```

```console
Background filefind daemon that indexes files and follows file system changes

Usage: filefindd [OPTIONS] [COMMAND]

Commands:
  start       Start the daemon and begin indexing
  stop        Stop the running daemon
  status      Check daemon status
  scan        Perform a one-time scan without starting the daemon, or have the running daemon scan
  stats       Show index statistics
  volumes     List indexed volumes
  detect      Detect available drives and their types
  reset       Delete the database and start fresh
  remove      Remove an indexed volume and all of its entries from the index
  prune       Remove database entries for files/directories that no longer exist
  completion  Generate shell completion scripts
  help        Print this message or the help of the given subcommand(s)

Options:
  -l, --log <LOG_LEVEL>  Set the log level [possible values: error, warn, info, debug, trace]
  -v, --verbose          Print verbose output
  -h, --help             Print help (see more with '--help')
  -V, --version          Print version
```

```console
System tray application that controls the filefind daemon

Usage: filefind-tray [OPTIONS] [COMMAND]

Commands:
  completion  Generate shell completion scripts
  help        Print this message or the help of the given subcommand(s)

Options:
  -f, --foreground   Run in foreground with console logging
  -l, --log <LEVEL>  Set the log level [possible values: error, warn, info, debug, trace]
  -v, --verbose      Enable verbose logging (shortcut for --log debug)
  -h, --help         Print help (see more with '--help')
  -V, --version      Print version
```

## Filemove

Copy and move files in parallel, and verify every copy against its source.

- Small files are copied by several threads, and large files with overlapping reads and writes.
- A copy is published under its final name only after it was verified, so a crash never leaves a partial file behind.
- A move within a volume renames, and a move to another volume removes each source after its copy was verified.
- A failed file is tried again and never stops the others.
- Files that another tool of this repository is using fail, and can be tried again when that tool is done.
- Finished files reach the filefind index while the transfer runs.

```console
Copy and move files in parallel with verification

Usage: filemove [OPTIONS] <COMMAND>

Commands:
  copy        Copy files and directories into a directory
  move        Move files and directories into a directory
  paste       Copy or move the files on the clipboard into a directory, as they were copied or cut
  drives      List the drives with their types
  jobs        List the jobs of the running queue
  pause       Pause a job of the running queue
  resume      Continue a job that is paused, was cancelled, or failed
  cancel      Stop a job of the running queue
  register    Let filemove perform the pastes and drops of Explorer, and add it to the context menu
  unregister  Remove filemove from Explorer again
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Options:
  -v, --verbose  Print every transferred file
  -h, --help     Print help
  -V, --version  Print version
```

```console
Copy files and directories into a directory

Usage: filemove copy [OPTIONS] <SOURCE>... <TARGET>

Arguments:
  <PATH>...  Files and directories to transfer, and last the directory that receives them, created when it is missing

Options:
  -V, --verify <MODE>      Verification after each file [possible values: none, size, hash]
  -c, --conflict <POLICY>  What to do when a target already exists [possible values: ask, skip, overwrite, older, rename]
  -t, --threads <COUNT>    Number of threads for small files
  -u, --unattended         Never ask, and skip a file where the conflict policy is to ask
  -l, --list <FILE>        Read more sources from a file, one per line
  -g, --no-gui             Run here with progress bars instead of in the queue of the window
  -p, --print              Show what would happen without changing anything
  -v, --verbose            Print every transferred file
  -h, --help               Print help (see more with '--help')
```

`filemove move` has the same arguments.
When the `filemove-gui` window is installed, the transfer goes to its queue and the command returns at once,
and the window is started when it does not run yet.
`filemove jobs` lists that queue, and `pause`, `resume`, and `cancel` take the number of a job in it.
`filemove paste <TARGET>` takes the files that were copied or cut in Explorer from the clipboard, on Windows only.
Without the window, or with `--no-gui`, the transfer runs in the terminal.
There the first Ctrl+C stops after the files in flight,
the second stops in the middle of them, and the third quits at once.

A new folder gets the dates and attributes of its source, and a folder that existed keeps its own attributes.
A move removes every source folder that it leaves empty.
One that was stopped keeps the folders that it was given until it continues and completes.
Links to folders, such as junctions, are not copied and fail with a reason,
but a move on the same drive renames them.
The computer does not go to sleep by itself during a transfer, except while it is paused.

`filemove drives` lists every drive as `nvme`, `ssd`, or `hdd`,
and tells whether the type was configured, detected, or is the default for a drive that cannot be detected,
such as a network share.
The type sets how many jobs may read from the drive and write to it at once, and how many threads a job uses.
Set the types and limits in the `[filemove]` section of the config file, or in the settings of the window.

### Filemove window

`filemove-gui` shows the queue with a row per transfer: its speed over time, the time left, and the current file.
Transfers can be paused, stopped, reordered, and tried again, and a row opens into the list of its files.
The queue is stored, so transfers that were interrupted continue at the next start.
Stopping or removing one of those instead deletes its partial copies.
A copy whose source is gone is kept and named in the row.
See [`crates/filemove-gui`](./crates/filemove-gui) for its keys.

### Filemove in Explorer

`filemove register` lets filemove perform what you paste or drop in Explorer, and `filemove unregister` turns it off.
[docs/filemove-explorer.md](./docs/filemove-explorer.md) describes the setup, the key that bypasses it, and its limits.

## Flipdate

Rename files and directories to use `yyyy.mm.dd` date format for files,
and `yyyy-mm-dd` for directories.

```console
Flip dates in file and directory names to start with year

Usage: flipdate [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or file

Options:
  -d, --dir                     Use directory rename mode
  -f, --force                   Overwrite existing
  -e, --extensions <EXTENSION>  Specify file extensions
  -y, --year                    Assume year is first in short dates
  -p, --print                   Only print changes without renaming
  -r, --recurse                 Recurse into subdirectories
  -s, --swap                    Swap year and day around
  -v, --verbose                 Print verbose output
  -h, --help                    Print help
  -V, --version                 Print version
```

## Track Rename

Format the artist and title tags of audio files and rename the files to match,
with `trackprint` for printing tags including the Serato data, and `crateprint` for printing Serato crates.
See the [crate README](./crates/track-rename/README.md) for details and the `[track_rename]` config section.

```console
Format and rename audio tracks

Usage: trackrename [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or audio file to format

Options:
  -a, --all-tags   Resave tags for all files with ID3v2.4
  -c, --convert    Convert failed MP3 files to AIFF using ffmpeg
  -g, --genre      Collect and save genre statistics
  -d, --debug      Enable debug prints
  -f, --force      Do not ask for confirmation
  -l, --log        Log files that can't be read
  -n, --no-state   Don't skip unchanged files since last run
  -o, --overwrite  Overwrite existing files when renaming
  -p, --print      Only print changes without modifying files
  -r, --rename     Rename all audio files
  -S, --silent     Suppress running index and directory output
  -s, --sort       Sort audio files by name
  -t, --tags-only  Only fix tags without renaming files
  -v, --verbose    Verbose output
  -h, --help       Print help
  -V, --version    Print version
```

```console
Print tag data

Usage: trackprint [OPTIONS] [PATHS]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATHS]...  Optional input directories or audio files

Options:
  -d, --debug    Enable debug prints
  -v, --verbose  Verbose output
  -h, --help     Print help
  -V, --version  Print version
```

```console
Print Serato crate contents

Usage: crateprint [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional path to a .crate file or Serato Subcrates directory. Defaults to ~/Music/_Serato_/Subcrates

Options:
  -t, --tracks   Show track file paths
  -v, --verbose  Verbose output (show columns and version)
  -h, --help     Print help
  -V, --version  Print version
```

## Vconvert

Convert video files to HEVC (H.265) format using ffmpeg hardware acceleration
(`hevc_videotoolbox` on Apple Silicon, `hevc_nvenc` elsewhere).
Tracks files needing conversion in the shared local `redb` database (`cli-tools.redb`) for safe concurrent processing.
Accepts multiple file and directory paths in one run, for example `vconvert clip.mkv movies series -r`.
Overlapping inputs are processed only once.
Without paths, scans the current directory.

```console
Convert video files to HEVC (H.265) format using ffmpeg hardware acceleration

Usage: vconvert [OPTIONS] [PATH]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]...  Input files or directories, defaults to the current directory

Options:
  -a, --all                          Convert all known video file types
  -b, --bitrate <BITRATE>            Minimum bitrate in kbps, overrides resolution based defaults
  -c, --count <COUNT>                Limit the number of files to convert
  -d, --delete                       Delete input files immediately instead of moving to trash
  -p, --print                        Print commands without running them
  -f, --force                        Overwrite existing output files
  -n, --include <INCLUDE>            Include files that match the given pattern
  -e, --exclude <EXCLUDE>            Exclude files that match the given pattern
  -t, --extension <EXTENSION>        Override file extensions to convert
  -o, --other                        Convert all known video file types except MP4 files
  -r, --recurse                      Recurse into subdirectories
  -k, --skip-convert                 Skip conversion
  -x, --delete-duplicates            Delete source file if converted x265 file already exists
  -m, --movie                        Movie mode: preserve MKV container, metadata, and selected stream languages
  -M, --skip-remux                   Skip remuxing
  -s, --sort [<ORDER>]               Sort files [possible values: bitrate, size, size-asc, duration, duration-asc, resolution, resolution-asc, impact, name]
  -v, --verbose                      Print verbose output
  -D, --from-db                      Process files from database instead of scanning
  -C, --clear-db                     Clear all entries from the database
  -S, --show-db                      Show database statistics and contents
  -E, --list-extensions              List file extension counts in the database
  -X, --clean-cache                  Remove stale entries from the scan cache
  -B, --max-bitrate <MAX_BITRATE>    Maximum bitrate in kbps
  -u, --min-duration <MIN_DURATION>  Minimum duration in seconds
  -U, --max-duration <MAX_DURATION>  Maximum duration in seconds
  -R, --min-resolution <PIXELS>      Skip files whose height as a 16:9 frame is smaller than PIXELS
  -L, --display-limit <LIMIT>        Maximum number of files to display
  -g, --encoder <ENCODER>            Hardware HEVC encoder (auto uses `VideoToolbox` on Apple Silicon and requires NVENC elsewhere) [possible values: auto, nvenc, videotoolbox]
  -h, --help                         Print help (see more with '--help')
  -V, --version                      Print version
```

### Filter Options

Without `--bitrate`, the minimum bitrate depends on the resolution and framerate of each file:

| Resolution      | Up to 30 fps | Above 30 fps |
| --------------- | ------------ | ------------ |
| 720p and below  | 4000 kbps    | 6000 kbps    |
| 1080p           | 8000 kbps    | 12000 kbps   |
| 1440p and above | 16000 kbps   | 24000 kbps   |

Portrait and non 16:9 videos use the tier of the 16:9 frame they fit in.
The tier values can be changed in the `[video_convert.bitrate_tiers]` config table.
An explicit `--bitrate` or config `bitrate` uses one limit for all files instead.

The filter options like
(`--bitrate`, `--max-bitrate`, `--min-duration`, `--extension`, `--count`)
work for both normal scanning mode and database mode (`--from-db`, `--show-db`).

With `--from-db`, pending files that were deleted or modified since the scan are dropped from the database,
so a changed file is only processed again after a new scan.

### Database Commands

```shell
# Normal scan and convert (updates database automatically)
vconvert /path/to/videos --recurse

# Show database contents and statistics
vconvert --show-db

# List file extension counts in database
vconvert --list-extensions

# Show only mkv files in database
vconvert --show-db --extension mkv

# Process files from database (skip rescanning)
vconvert --from-db

# Process only files between 8-20 Mbps from database
vconvert --from-db --bitrate 8000 --max-bitrate 20000

# Process files sorted by bitrate (highest first)
vconvert --from-db --sort bitrate

# Clear the database
vconvert --clear-db

# Remove stale entries from the scan cache (files that no longer exist on disk)
vconvert --clean-cache
```

### Configuration

Filter options can also be set in the config file (`~/.config/cli-tools.toml`):

```toml
[video_convert]
bitrate = 8000           # Minimum bitrate threshold (kbps)
max_bitrate = 50000      # Maximum bitrate threshold (kbps)
min_duration = 60        # Minimum duration (seconds)
max_duration = 7200      # Maximum duration (seconds)
min_resolution = 1000    # Minimum height of the 16:9 frame a video fits in, 1080 for 1920x800
count = 10               # Limit number of files to process
sort = "bitrate"         # Sort order (highest bitrate first)
recurse = true           # Recurse into subdirectories
display_limit = 100      # Max files to display (0 = all)
```

CLI arguments take priority over config file values.

## Vres

Add video resolution labels to filenames based on actual video dimensions.

```console
Add video resolution to filenames

Usage: vres [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or file path

Options:
  -D, --debug              Enable debug prints
  -x, --delete [<DELETE>]  Delete files with width or height smaller than limit (default: 500)
  -f, --force              Overwrite existing files
  -C, --no-cache           Skip the shared scan cache and re-probe every file
  -p, --print              Only print file names without renaming or deleting
  -r, --recurse            Recurse into subdirectories
  -v, --verbose            Print verbose output
  -h, --help               Print help
  -V, --version            Print version
```

## Vstats

Collect and print video file statistics.
Finds all video files in a directory, probes them with ffprobe in parallel,
and prints aggregate statistics including resolution distribution,
duration, codec, bitrate, and file size summaries.

```console
Collect and print video file statistics

Usage: vstats [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or file

Options:
  -r, --recurse   Recurse into subdirectories
  -C, --no-cache  Skip the shared scan cache and re-probe every file
  -v, --verbose   Print verbose per-file output
  -h, --help      Print help
  -V, --version   Print version
```

## Thumbs

Create thumbnail sheets for video files using ffmpeg.

```console
Create thumbnail sheets for video files using ffmpeg

Usage: thumbs [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or file

Options:
  -f, --force              Overwrite existing thumbnail files
  -p, --print              Print commands without running them
  -r, --recurse            Recurse into subdirectories
  -c, --cols <COLS>        Number of columns in the thumbnail grid
  -w, --rows <ROWS>        Number of rows in the thumbnail grid
  -s, --scale <WIDTH>      Thumbnail width in pixels
  -a, --padding <PIXELS>   Padding between tiles in pixels
  -t, --fontsize <SIZE>    Font size for timestamp overlay
  -F, --font <FONT>        Custom font file path for timestamp and header overlays
  -j, --jobs <JOBS>        Number of concurrent thumbnail jobs
  -C, --no-cache           Skip the shared scan cache and re-probe every file
  -q, --quality <QUALITY>  JPEG quality (1-31, lower is better)
  -v, --verbose            Print verbose output
  -h, --help               Print help
  -V, --version            Print version
```

## Visaparse

Parse Finvoice credit card statements, store them incrementally in `cli-tools.redb`,
print terminal statistics with Unicode charts,
and export CSV, multi-sheet Excel workbooks with embedded charts,
and self-contained offline interactive HTML reports across one or more years.
Pass a directory to `-o` for `VISA.csv`, `VISA.xlsx`, and `VISA.html`,
or pass `report.csv`, `report.xlsx`, or `report.html` to write matching files side by side.
Use `visaparse import`, `visaparse report`, `visaparse stats`, and `visaparse status` for stored multi-year statements.
Stored statements let you generate reports without re-parsing unchanged XML files.

```console
Parse Finvoice XML credit card statement files

Usage: visaparse [OPTIONS] [PATH] [COMMAND]

Commands:
  import      Incrementally import XML statements into `cli-tools.redb`
  report      Generate HTML, Excel, or CSV reports from stored `cli-tools.redb` data
  stats       Print terminal statistics and charts from `cli-tools.redb` or an XML path
  status      Inspect or maintain stored statement data in `cli-tools.redb`
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional input directory or XML file path

Options:
  -o, --output <OUTPUT_PATH>  Optional output path (default is the input directory)
  -p, --print                 Only print information without writing to file
  -n, --number <NUMBER>       How many top merchant totals to print in terminal output
  -H, --html                  Also generate an interactive offline HTML report
  -D, --no-db                 Skip syncing parsed statements into `cli-tools.redb`
  -G, --no-charts             Disable Unicode bar charts and sparklines in terminal output
  -v, --verbose               Print verbose output
  -h, --help                  Print help
  -V, --version               Print version
```

## Qtorrent

Add torrents to qBittorrent with automatic file renaming.
Parses `.torrent` files and adds them to qBittorrent,
automatically setting the output filename or folder name based on the torrent filename.
For multi-file torrents,
offers to rename the root folder and supports filtering files by extension, name, or minimum size.

```console
Add torrents to qBittorrent with automatic file renaming

Usage: qtorrent [OPTIONS] [PATH]... [COMMAND]

Commands:
  info        Show info and statistics for existing torrents in qBittorrent
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]...  Optional input paths with torrent files or directories

Options:
  -H, --host <HOST>          qBittorrent WebUI host
  -P, --port <PORT>          qBittorrent WebUI port
  -u, --username <USER>      qBittorrent WebUI username
  -w, --password <PASS>      qBittorrent WebUI password
  -s, --save-path <PATH>     Save path for downloaded files
  -c, --category <CATEGORY>  Category for the torrent
  -t, --tags <TAGS>          Tags for the torrent (comma-separated)
  -a, --paused               Add torrent in paused state
  -p, --dryrun               Print what would be done without actually adding torrents
  -o, --offline              Offline mode: skip qBittorrent connection entirely (implies dryrun)
  -y, --yes                  Skip confirmation prompts
  -A, --auto-rename          Automatically apply the suggested rename in non-interactive (`--yes`) runs
  -e, --skip-ext <EXT>       File extensions to skip (e.g., nfo, txt)
  -k, --skip-dir <NAME>      Directory names to skip (case-insensitive full name match)
  -m, --min-size <MB>        Minimum file size in MB (files smaller than this will be skipped)
  -i, --include-images       Include image files (.jpg, .jpeg, .png)
  -M, --min-image-size <KB>  Minimum image file size in KB
  -r, --recurse              Recurse into subdirectories when searching for torrent files
  -x, --skip-existing        Skip rename prompts for existing torrents
  -n, --include <INCLUDE>    Include only torrent files whose name matches the given glob pattern
  -X, --exclude <EXCLUDE>    Exclude torrent files whose name matches the given glob pattern
  -v, --verbose              Print verbose output
  -h, --help                 Print help (see more with '--help')
  -V, --version              Print version
```

### Info subcommand

Show statistics for existing torrents: total count, total size,
completed size, downloading, and not-yet-started sizes.

Print modes:

- Default: summary statistics only
- `--list`: one line per torrent with progress, size, name, save path, and tags
- `--list --verbose`: same as list but also shows ratio, added date, and completed date
- `--verbose`: full multi-line detail per torrent with all fields

Torrents are sorted by name by default. Use `--sort` to change the order.

```console
Show info and statistics for existing torrents in qBittorrent

Usage: qtorrent info [OPTIONS]

Options:
  -s, --sort <SORT>      Sort torrents [default: name] [possible values: name, size, path]
  -l, --list             Print one line per torrent
  -H, --host <HOST>      qBittorrent WebUI host
  -P, --port <PORT>      qBittorrent WebUI port
  -u, --username <USER>  qBittorrent WebUI username
  -w, --password <PASS>  qBittorrent WebUI password
  -v, --verbose          Print verbose output
  -h, --help             Print help (see more with '--help')
```

## Rsbump

Bump the Rust projects under the given paths, or the current directory, to the local Rust toolchain version.
Sets `rust-version` in `Cargo.toml`, keeping its number of components,
and pins `rust` images in Dockerfiles to the same version, so `rust:1-slim-trixie` becomes `rust:1.100-slim-trixie`.
A pinned image digest is replaced with the current digest of the new tag from Docker Hub.
Workspace members resolve to their workspace root, and projects are processed in parallel.
Projects in a git repository with uncommitted changes are skipped unless `--force` is given.
Upgrading dependencies needs `cargo upgrade` from `cargo-edit`.

```console
Bump Rust projects to the local Rust toolchain version

Usage: rsbump [OPTIONS] [PATHS]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATHS]...  Directories or Cargo.toml files to search for Rust projects. Defaults to current directory

Options:
  -u, --update         Upgrade dependencies with "cargo upgrade --incompatible" and "cargo update"
  -c, --clean          Run "cargo clean"
  -k, --check          Run "cargo clippy --fix" and "cargo test" after updating
  -g, --commit         Commit the changes in each git repository
  -f, --force          Include projects whose git repository has uncommitted changes
  -p, --print          Only print what would change without changing anything
  -j, --jobs <N>       Number of projects processed in parallel. Defaults to the number of CPUs
  -m, --max-depth <N>  Maximum directory depth when searching for projects [default: 5]
  -v, --verbose        Print the output of successful commands too
  -h, --help           Print help
  -V, --version        Print version
```

## Rsorder

Check and fix the order of items in Rust source files,
following the rule in [`.agents/rules/code-organization.md`](./.agents/rules/code-organization.md).
Reports each misplaced item once, naming the item it belongs before or after, at file scope,
in inline modules, and in inherent impl blocks, and exits with 1 when it finds any.
Check mode also emits non-failing guideline warnings by default for files exceeding the non-test line limit (default 1000),
missing `//!` module docs and item docstrings, missing `# Errors` doc sections on public `Result` functions,
partially documented struct fields or enum variants, and nested `mod` declarations inside `#[cfg(test)]` modules.
Warnings are hidden under `--quiet` and `--fix`, and `--deny-warnings` exits with 1 when any are found.
`--fix` moves the items into place, keeping the comments and attributes above each item with it,
and a comment right below an item when a blank line follows it.
It only writes a file when the result parses, holds the same items and lines, and passes the check.
Everything from the first `#[cfg(test)]` module onward is left as written.
The pre-commit hook runs it in fix mode on the staged Rust files, and the xtask test group and CI run the check.

```console
Check and fix the order of items in Rust source files

Usage: rsorder [OPTIONS] [PATHS]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATHS]...  Rust files or directories to check. Defaults to the current directory

Options:
  -f, --fix                Move misplaced items into place
  -x, --exclude <PATH>     Skip paths containing this directory or file path, in addition to "target"
  -n, --no-ignore          Do not skip paths ignored by git
  -l, --max-lines <LINES>  Warn when a file exceeds this many non-test lines (default: 1000, 0 disables)
  -d, --no-docs            Skip docstring, `# Errors`, and member-doc consistency warnings
  -W, --no-warnings        Disable all non-order warnings
  -D, --deny-warnings      Treat warnings as errors and exit with 1 when any are found
  -q, --quiet              Only print violations and errors
  -v, --verbose            Print every processed file
  -h, --help               Print help
  -V, --version            Print version
```

## Rxrename

Remove a trailing `_1` from file names, for example `clip_1.mp4` becomes `clip.mp4`.
Operates on the given directory only unless `--recurse` is passed.
When the unsuffixed file already exists, it is moved to the system trash by default,
or permanently deleted with `--delete`.
Files that cannot be processed are reported, and the run exits with an error at the end.

```console
Remove a trailing '_1' from filenames

Usage: rxrename [OPTIONS] [ROOT] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [ROOT]  Root directory to scan. Defaults to current directory

Options:
  -D, --delete   Permanently delete conflicting files instead of moving them to system trash
  -d, --dryrun   Only print what would be done without making changes
  -r, --recurse  Recurse into subdirectories
  -t, --trash    Move conflicting files to system trash (default behavior)
  -v, --verbose  Print verbose output
  -h, --help     Print help
  -V, --version  Print version
```

## Slb

Check and format prose in code comments, docstrings, and Markdown with semantic line breaks.
Lines are broken at sentence and clause boundaries within a soft 120 character limit,
which may be exceeded by up to 10 characters when that gives a better break than stopping short.
`--strict` turns the limit into a hard cap that is never exceeded.
A sentence that does not fit on one line is spread evenly over the lines it needs.
In long sentences, a colon after an introduction of three words or more takes its own line
whenever the clause it introduces carries on past it,
so the explanation or list starts on a line of its own.
Text inside backticks, Markdown links, and inline formatting such as `**bold**`, `_italic_`,
and `~~strikethrough~~` is never broken, and a span that was split by hand is joined back together.
Semicolons are rewritten as separate sentences.
An em dash becomes a period and a new sentence, or a colon where the text before it names what follows.
A pair of dashes that encloses a short phrase becomes a pair of commas,
but a pair whose enclosed span carries its own verb reads as a full clause,
so it is left for a person to reword instead of becoming a comma splice.
A dash that is kept never ends or starts a line.
Aligned column blocks, such as the environment table of a usage comment, are left as they are.
In Python, the quotes of a docstring that needs more than one line are moved onto lines of their own,
while a docstring holding one sentence that fits is written on a single line with its quotes around it.
A Markdown list item keeps all of its prose on the line its marker starts when the prose fits there,
which keeps the list readable in the raw text,
and an item too long for one line is broken at its sentence and clause boundaries like any other prose.
Slash-delimited regex literals are protected across supported source languages.
When ambiguous slash syntax could hide a multiline string or comment, the remaining source is left unchanged.
With `--trailing`, a comment sharing a line with code is moved onto its own line above it.
That rule rewrites code lines and the result often reads worse than the original, so it is off by default.
A trailing comment whose code line already has a comment above it is reported but not moved,
since the two notes would be reflowed into one sentence.
With `--lines`, only the lines named are checked and fixed,
which keeps a run over an edited file from reflowing the paragraphs that were not touched.
The forms a selection can take are described under Line selection below.
The line limit is read from project config files such as `.editorconfig`, `rustfmt.toml`, and `pyproject.toml`.
Paths ignored by git are skipped, unless `--no-ignore` says otherwise.
Files are checked in parallel, one worker per core unless `--jobs` says otherwise,
and the report is printed in file order so a run is reproducible.
The default mode reports violations and exits with code 1.
Use `--fix` to rewrite files, `--print` to show a diff,
or `--stdin` to format text from stdin for editor and git hook integration.

```console
Check and format prose in comments, docstrings, and Markdown with semantic line breaks

Usage: slb [OPTIONS] [PATHS]... [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATHS]...  Files or directories to check. Defaults to the current directory

Options:
  -f, --fix                     Rewrite files in place
  -p, --print                   Show the changes fix mode would make without writing
  -j, --join-sentences          Also pack consecutive short sentences up to the line limit
  -w, --width <N>               Maximum line length including indentation and comment marker (default: from project config or 120)
  -i, --ignore-project-config   Do not read the line length from project config files such as .editorconfig, rustfmt.toml, or pyproject.toml
  -c, --config <PATH>           Path to a repository config file (default: slb.toml or .slb.toml in the target directory or a parent)
  -R, --rules <RULES>           Rules to enable [possible values: too-long, mid-clause, semicolon, em-dash, trailing, docstring]
  -T, --trailing                Also move trailing comments to their own line above the code
  -l, --lines <RANGES>          Only check and fix these lines, for example "10-25" or "src/main.rs:14"
  -e, --extensions <EXTENSION>  Only process files with these extensions
  -x, --exclude <PATTERN>       Skip paths with a directory or file name equal to this text, in addition to the default excludes
  -n, --no-ignore               Do not skip paths ignored by git
  -t, --type <KIND>             Force the file kind, required with --stdin unless --stdin-filepath is given [possible values: rust, c, csharp, javascript, jsx, go, groovy, dart, python, shell, toml, yaml, dockerfile, makefile, cmake, ruby, sql, lua, markdown]
  -s, --stdin                   Read text from stdin and write the formatted result to stdout
  -F, --stdin-filepath <PATH>   File path used to infer file kind and project config when reading from --stdin
  -b, --word-break              Allow plain word boundaries even when a semantic boundary also fits
  -S, --strict                  Treat the width as a hard cap instead of allowing a small overflow past it
  -J, --jobs <N>                Number of worker threads, 0 for one per core [default: 0]
  -q, --quiet                   Only print the summary
  -v, --verbose                 Print processed files and the resolved line width
  -h, --help                    Print help (see more with '--help')
  -V, --version                 Print version
```

### Line selection

`--lines` limits both checking and fixing to the lines it names,
so a run over a file that was just edited leaves the paragraphs that were not touched alone.
This is what makes the tool usable from an editor hook or from a coding agent,
which changes a handful of lines and wants a diff of the same size.

A value is either lines and ranges for a single file,
or a location in the form the violation report prints.

| Value                   | Selects                                     |
| ----------------------- | ------------------------------------------- |
| `14`                    | line 14                                     |
| `10-25`                 | lines 10 to 25                              |
| `10-25,40`              | lines 10 to 25 and line 40                  |
| `src/main.rs:14`        | line 14 of that file                        |
| `src/main.rs:14-20`     | lines 14 to 20 of that file                 |
| `src/main.rs:14:33`     | line 14 of that file, the column is ignored |
| `src/main.rs:14,20`     | lines 14 and 20 of that file                |
| `src/a.rs:5,src/b.rs:9` | line 5 of one file and line 9 of another    |

Commas separate the parts of a value,
and a part without a path belongs to the file the part before it named,
so the path only has to be written once.
The column is ignored so that a line of the report can be pasted back in as the thing to fix.
Line numbers are read from the end of a value, so a Windows path keeps its drive letter.
`--lines` can be repeated, and each one starts over,
so a plain range in one of them never picks up the file named in another.

A location names the file to work on,
so no path argument is needed when the value already carries one.
A file named that way also skips the extension filter,
which means a location works for a file type the config does not list.

```shell
# Fix only the lines that were edited, in one file
slb --fix --lines 10-25 src/main.rs

# Fix one line of one file, naming no path of its own
slb --fix --lines src/main.rs:14

# Paste a reported violation back in, column and all
slb --fix --lines client/GameMain.cpp:1414:33

# Select several ranges of the same file, writing the path once
slb --fix --lines src/main.rs:14,20-25,40

# Select lines in more than one file
slb --fix --lines src/a.rs:5,src/b.rs:9

# Report the violations of the changed lines without fixing them
slb --lines src/main.rs:14-20

# Format the selected lines of text on stdin
slb --stdin --type rust --lines 10-25 < src/main.rs
```

Selecting a line takes the whole paragraph or comment block holding it,
since reflow joins and splits a paragraph as one unit,
and half of a reflowed paragraph would read worse than either whole.
A trailing comment is matched line by line instead, because that rule works that way.

The selection applies to the default reporting mode as well as to `--fix`,
so a check over the changed lines alone still exits with code 1 when one of them is wrong.
After a fix the selection follows the lines to where they moved,
so a violation that could not be repaired is still reported even when the fix pushed it further down the file.

Two combinations are refused rather than guessed at.
Plain ranges with more than one file would apply the same line numbers to every one of them,
so a location is required once the run covers more than a single file.
Mixing plain ranges with locations in one value leaves it unclear which file the plain ranges belong to.
With `--stdin` only plain ranges are accepted, since the text has no path.

### Repository config

A repository can place an `slb.toml` or `.slb.toml` file at its root (or in a subdirectory)
to override settings from `~/.config/cli-tools.toml` using the same keys at the top level.
`slb` walks up from the target path and stops at the git repository root,
or loads the file given with `--config`.
Command line options win over the repository config, which wins over the user config.
Entries in `exclude` are added to the resolved exclude list and match relative to the config file's directory,
so a repository can skip paths such as test fixtures even when `slb` is run from a subdirectory:

```toml
exclude = ["crates/slb/tests/fixtures"]
```

## Xtask

Run a project's tasks from an `xtask.toml` task file in parallel,
with dependencies, priorities, exclusive resource locks, live output, and a log per task.
The task file is found in the current directory or its parents up to the git repository root,
and declares project specific flags such as `-a, --all` that combine with the generic options below.
Task groups such as `test` and `install` keep separate task sets in one file, selected by name as in `xtask install`.
Every Rust project also gets the built-in `check`, `bump`, and `update` groups without any task file:
`xtask check` formats, applies clippy fixes, builds, and runs the tests with nextest when it is installed,
`xtask bump -c` bumps the version and commits it,
and `xtask update -c` upgrades the dependencies, runs the checks, and commits the result.
`xtask clean` inspects and removes stale Rust, CMake, and platform toolchain
or package manager caches with `-d/--dryrun` for size checks and `-f/--force` for non-interactive cleanup,
and every project gets the built-in `cache-check` and `cache-clean` tasks.
Projects can also use it as a library and add their own Rust builtins.
See the [crate README](./crates/xtask/README.md) for the task file reference.

```console
Run a project's tasks from xtask.toml in parallel

Usage: xtask [OPTIONS] [TASK|GROUP]... [COMMAND]

Commands:
  clean       Inspect and clean build artifacts and toolchain or package manager caches
  list        List the resolved tasks of every group, or of the named groups and tasks, without running them
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [TASK|GROUP]...  Task groups and task IDs to run with their prerequisites, instead of the default tasks

Options:
  -j, --jobs <N>         Maximum number of tasks to run concurrently [default: min(CPUs, 6)]
  -f, --fail-fast        Stop starting new tasks after the first failure
  -S, --scope <SCOPE>    Only select tasks tagged with this scope or a scope it includes
  -C, --config <PATH>    Path to the task file [default: xtask.toml in the current directory or a parent]
  -O, --output <OUTPUT>  Output style: interactive progress, CI log stream, or plain lines [possible values: auto, rich, ci, plain]
  -K, --color <COLOR>    When to use ANSI colors [possible values: auto, always, never]
  -T, --tail-lines <N>   Live output lines shown per running task in rich mode, 0 for a spinner only
  -d, --dryrun           Print the resolved commands or cache sizes without modifying anything
  -v, --verbose          Print commands as they run
  -h, --help             Print help (see more with '--help')
  -V, --version          Print version
```

## Vtag

```console
Create git version tags for a project (CMake, Python, Rust)

Usage: vtag [OPTIONS] [PATH] [COMMAND]

Commands:
  completion  Generate shell completion script
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [PATH]  Optional project directory in a git repository, such as a subdirectory. Defaults to current directory

Options:
  -d, --dryrun               Only print information without creating or pushing tags
  -p, --push                 Push tags to remote
  -n, --new                  Only push new tags that did not exist locally
  -s, --single               Use a single push to push all tags
  -m, --all-branches         Walk merged side branches as well instead of only first-parent history
  -R, --remote <REMOTE>      Git remote name to push tags to [default: origin]
  -T, --type <TYPE>          Override project type detection [possible values: cmake, python, rust]
  -v, --verbose              Print verbose output
  -t, --tag-prefix <PREFIX>  Prefix for the tag names, for example "rust-" for tags like rust-v1.2.3 [default: ""]
  -h, --help                 Print help
  -V, --version              Print version
```

## Development

### Required Tools

`./setup-dev.sh` updates the Rust toolchains with `rustup update` and installs the development tools.
It installs or upgrades cargo-edit, cargo-fuzz, cargo-llvm-cov, cargo-mutants, cargo-nextest,
and slb with `cargo install --locked`,
adds the nightly toolchain and the LLVM tools, installs the git hooks with prek,
and on macOS installs bun, ffmpeg, jq, prek, shellcheck, shfmt, and uv with Homebrew when they are missing.

```shell
./setup-dev.sh
# Show the commands without running them
./setup-dev.sh --dryrun
```

### Testing

This project uses [cargo-nextest](https://nexte.st/) for faster test execution with better output.

```shell
# Run tests with nextest
cargo nextest run --workspace

# Run tests with standard cargo test
cargo test --workspace

# Run tests for a single crate
cargo test -p cli-tools-slb

# Run the format and item order checks, clippy, every test, and each fuzz target for 30 seconds
# through the xtask test group
./test.sh

# Deeper property tests and longer fuzzing, or skip fuzzing
./test.sh --cases 20000 --fuzz-time 300
./test.sh --no-fuzz
```

Property tests use [proptest](https://github.com/proptest-rs/proptest)
and run as part of `cargo test` with 256 generated cases each.
Set `PROPTEST_CASES` to run more.
They live in `tests/*_property_tests.rs` files,
or in a `test_*_properties` module when they need private items.

Fuzz targets use [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and the nightly toolchain,
and live in their own workspace under `fuzz/`.
See [fuzz/README.md](fuzz/README.md).

```shell
rustup toolchain install nightly
cargo install --locked cargo-fuzz
```

Mutation testing uses [cargo-mutants](https://github.com/sourcefrog/cargo-mutants), configured in `.cargo/mutants.toml`.
`./mutants.sh` runs diff-scoped checks or named high-value pure-logic target presets
(`common`, `media`, `dupefind`, `dots`, `rsorder`, `vconvert`, `filefind-common`, `filefind-daemon`, `filemove`,
`dirmove`, `serato`, `track-rename`, `slb`, `core`, or `all`),
and `xtask` exposes opt-in `mutants`, `mutants-core`, and `mutants-all` groups.

```shell
# Mutate only lines touched relative to HEAD
./mutants.sh --diff
cargo run --bin xtask -- mutants

# Run a named target preset, or list its mutants without running tests
./mutants.sh --target rsorder
./mutants.sh --list --target all
```

`./miri.sh` runs the unit tests of the Serato tag parsers under [Miri](https://github.com/rust-lang/miri),
which detects undefined behavior, and `xtask` exposes it as the opt-in `miri` group.

```shell
# Install nightly Miri, then run the tests
./miri.sh --install
cargo run --bin xtask -- miri
```

Filesystem tests build nested temporary trees with `cli_tools_common::test_support::TempTree`,
enabled by the `test-support` feature of `cli-tools-common` as a dev-dependency.

### Code Coverage

Code coverage is generated using [cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov).

```shell
# Run tests with coverage (text output)
cargo llvm-cov nextest --workspace

# Generate HTML coverage report
cargo llvm-cov nextest --workspace --html

# Generate and open HTML report in browser
cargo llvm-cov nextest --workspace --html --open
```

The HTML report is generated in `target/llvm-cov/html/`.

### Benchmarks

Benchmarks use [Criterion.rs](https://github.com/criterion-rs/criterion.rs)
and live in each crate's `benches/` directory.

```shell
# Run all benchmarks
cargo bench

# Run a specific benchmark suite
cargo bench --bench date
cargo bench --bench dir_move
cargo bench --bench dupe_find
cargo bench --bench format
cargo bench --bench lib
cargo bench --bench resolution
cargo bench --bench semantic_line_breaks

# Run benchmarks matching a filter pattern
cargo bench -- normalize_stem

# Quick benchmark run for faster local feedback
cargo bench -- --quick
```

Criterion reports are generated under `target/criterion/`.

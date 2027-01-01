# cli-tools-xtask

Parallel task runner driven by an `xtask.toml` task file.

It runs a project's checks, tests, and other tasks in parallel
while respecting dependencies, priorities, and exclusive resource locks,
streams live output, writes a full log per task,
and ends with a recap of the failed tasks and a one line result.

```shell
cargo run --bin xtask -- -h
cargo test -p cli-tools-xtask
cargo install --locked --path crates/xtask
```

## Running tasks

`xtask` looks for `xtask.toml` in the current directory and its parents,
stopping at the root of the git repository.
Outside a git repository only the current directory is checked.
Use `-C, --config <PATH>` to point at another file.
Relative paths in the task file resolve against the directory that contains it.

```shell
# Run every task the flags enable
xtask

# Project flags declared in the task file combine like any short options
xtask -ac

# Run selected tasks and their prerequisites
xtask cargo-fmt cargo-clippy

# Run a task group, alone or together with other groups and tasks
xtask install
xtask test cargo-fmt

# Show the tasks of every group, or of one group
xtask list
xtask list test
xtask list --verbose

# Show what would run
xtask --dryrun -a

# Show what a task group or task does
xtask install -h
xtask cargo-fmt -h
```

Without a task file, a Rust project runs the [built-in Rust tasks](#built-in-rust-tasks).

Without task IDs or group names, `xtask` runs the tasks that belong to no group
and the tasks of `default_group`, both filtered by the flags and `--scope`.
Naming a group runs only that group's tasks, plus the prerequisites they name in `deps` from any group.
See [Task groups](#task-groups).

`xtask list` without names lists every group, the default group first, followed by the tasks that belong to no group.
Grouped sections list tasks in the order the scheduler prefers them,
lowest `priority` first among the tasks whose `deps` and `after` tasks come earlier.
The `Ungrouped tasks` section is sorted alphabetically by task ID.
Each task shows its ID and label by default,
and `--verbose` adds its `when` condition, `deps`, `after` tasks, and locks.
Tasks of the selection that their conditions turn off with the current flags are listed in place,
dimmed when ANSI colors are active and marked `(off)` when colors are disabled, and the header counts them separately.
Both `list` and normal runs validate the selected tasks and their hard prerequisites.
An `after` entry must name a task in the file, but only orders tasks that are both selected.

A skipped task blocks anything that needs it through `deps`.
Tasks ordered with `after` can still run once it finishes.
If you request a blocked task by ID, `xtask` exits unsuccessfully even if no task failed.
A project flag given on the command line that none of the selected tasks use gets a note before the run,
which catches a flag meant for another group, such as `xtask -c test`.

Each task's outcome is printed once, when it finishes.
The run then ends with the failure recap, followed by the totals, the log directory, and any notes:

```console
=== FAILURES ===

FAIL cargo-clippy — Rust lints (14.2s)
  Error:  Command exited with status 101: cargo clippy --workspace -- -Dwarnings
  Log:    target/xtask-logs/20261124T120000Z/cargo-clippy.log
  Re-run: xtask --all cargo-clippy
  ...

Result: 27 passed, 1 failed, 1 blocked, 0 skipped (wall: 6m 52s, cumulative: 17m 12s, speedup: 2.51x)
Logs:   target/xtask-logs/20261124T120000Z
Note:   Rust coverage: target/llvm-cov/html/index.html
```

The output adapts to the terminal.
`--output auto` uses the interactive progress view on a terminal, a CI log stream when `CI` is set,
and plain timestamped lines otherwise.
`--color auto` honors `NO_COLOR`, `CLICOLOR_FORCE`, `CLICOLOR=0`, `GITHUB_ACTIONS`, and `TERM=dumb`.
In CI mode on GitHub Actions, failures are also emitted as `::error` annotations and grouped log sections.
The interactive view shows the latest output lines of each running task.
By default a single running task shows 8 lines, two tasks show 5 lines each, and three show 3 lines each.
More tasks, or a terminal shorter than 24 rows, show one line per task.
`--tail-lines` sets a fixed count instead, still limited by the terminal height.

Defaults for `output`, `color`, `jobs`, `tail_lines`, and `fail_fast`
can be set in the `[xtask]` section of `~/.config/cli-tools.toml`.
Command line options override the task file `[settings]`, which override the user config.

## Built-in Rust tasks

Every Rust project gets the `check`, `bump`, and `update` task groups and their flags,
so they work in any Rust repository without setting anything up.
A Cargo workspace without a task file runs them alone, and plain `xtask` runs the `check` group there.
With a task file next to a `Cargo.toml`, they are merged into the task file.

```shell
# Format, apply clippy fixes, format again, build, and test, stopping at the first failure
xtask check

# Bump the patch version and update the workspace packages in the lock file
xtask bump

# Bump the minor version and commit only the Cargo.toml and Cargo.lock changes
xtask bump -nc

# Upgrade the dependencies, update the lock file, run the checks and tests, and commit the Cargo file changes
xtask update -c
```

The `check` group runs these tasks one after another, like a chain of `&&` commands:

| Task              | Runs                                                                                    |
|-------------------|-----------------------------------------------------------------------------------------|
| `rust-fmt`        | `cargo fmt --all`                                                                       |
| `rust-clippy-fix` | `cargo clippy --workspace --all-targets --no-deps --fix --allow-dirty`, `cargo fmt --all` |
| `rust-build`      | `cargo build --workspace`                                                               |
| `rust-test`       | `cargo nextest run --workspace` and the doc tests, or `cargo test --workspace`          |

`rust-test` uses `cargo nextest` when it is installed, passing when the workspace has no tests,
and then runs `cargo test --workspace --doc` when a workspace target has doc tests, since nextest does not run them.
Without nextest it runs `cargo test --workspace`.

The `bump` group bumps the version part that `-m, --major`, `-n, --minor`, or `-p, --patch` selects, patch by default,
and then runs `cargo update --workspace` when there is a lock file.
xtask edits the manifests itself, so no other tool is needed,
and keeps their formatting and comments since only the edited values change.
It bumps `workspace.package.version` and every member's own `package.version`,
and members that inherit the workspace version follow it.
Path dependencies on a bumped package get the new version as their `version` requirement,
keeping its operator and precision, so `"0.3"` becomes `"0.4"` and `"=1.2.3"` becomes `"=1.2.4"`.
A pre-release becomes its release when that is the version the bump would reach,
so a minor bump of `1.2.0-rc.1` gives `1.2.0` and a patch bump of `1.2.3-rc.1` gives `1.2.3`.
With `-c, --commit` it first checks that no `Cargo.toml` or `Cargo.lock` file has uncommitted changes,
and once the bump passes it commits only those files, leaving anything else already staged out of the commit.
The bump sets the `VERSION` variable for later tasks.

The `update` group upgrades the dependency requirements with `cargo upgrade --incompatible`
from [cargo-edit](https://github.com/killercup/cargo-edit), updates the lock file with `cargo update`,
and then runs the `check` tasks.
Without `cargo upgrade` installed, the upgrade is skipped with a warning on how to install it,
and the run continues with `cargo update`, which stays within the current version requirements.
With `-c, --commit` it checks for uncommitted Cargo file changes first, like `bump`,
and commits only the `Cargo.toml` and `Cargo.lock` files once the checks and tests pass.

The project task file takes precedence over the built-in tasks:

- Every built-in task is a Rust builtin named like the task,
  so a project runner that registers a builtin with that name replaces what the task runs.
- A project flag, group, or task replaces the built-in one with the same name.
  A project task with the ID of a built-in task replaces it inside the built-in group too,
  for example a `rust-test` task that runs the project's own test script.
- A built-in flag whose short option a project flag uses keeps only its long option.
- A built-in group is left out when a project task has its name,
  and built-in tasks that no group or task refers to any more are left out of the run.
- Project groups and tasks can list or depend on the built-in tasks, for example `deps = ["rust-bump-version"]`.
- A task file without tasks of its own and without `default_group` runs the `check` group by default.

The `[rust_preset]` table configures the built-in tasks:

```toml
[rust_preset]
# Merge the built-in Rust tasks into this task file (default: true)
enabled = true
# Commit message of the version bump, {version} is the new version (default: "Bump version to {version}")
commit_message = "build: bump version to {version}"
# Commit message of the dependency update (default: "cargo update")
update_commit_message = "cargo update"
```

## Build artifact and cache cleaning

`xtask clean` inspects and removes stale build artifacts and caches across projects and global toolchains.
It works inside any repository, inside a Cargo workspace without a task file, or outside any repository.
Every task file also receives the built-in `cache-check` and `cache-clean` groups unless `[clean].enabled = false`,
and tasks can invoke the `cache-check` and `cache-clean` builtins directly (for example inside an `install` group).

```shell
# Check and report cache sizes and threshold warnings without deleting anything
xtask clean -d
xtask clean --dryrun --quiet

# Delete caches older than 7 days that are at least 100 MB (prompts on TTY unless -f/--force is given)
xtask clean -a 7 -s 100MB
xtask clean -f -p ~/Developer

# Run the built-in repository check or clean tasks
xtask cache-check
xtask cache-clean
```

`xtask clean` discovers Rust `target/` directories (including nested workspaces and redirected Cargo targets)
and out-of-source CMake build directories.
A redirected target directory counts only when it holds the `CACHEDIR.TAG` or `.rustc_info.json` file Cargo writes.
A CMake build directory holds `CMakeCache.txt` and `CMakeFiles` without `CMakeLists.txt` or `.git`,
and its cache names a source directory outside of it. Any other directory with a `CMakeCache.txt` is left alone.
It also inspects platform-specific global caches when they exist on disk:

- Cross-platform: `go-build` (`$GOCACHE` or OS cache dir), `ccache` (`$CCACHE_DIR` or OS cache dir),
  and `cargo-registry` (`${CARGO_HOME:-~/.cargo}/registry/cache` and `registry/src`).
  Unpacked sources under `registry/src` are removed one crate directory at a time,
  judged by the `.cargo-ok` marker Cargo writes when it unpacks the crate,
  since the source files keep the timestamps of their archive.
- macOS: `xcode-derived-data`, `xcode-caches`, and `homebrew`.
- Windows: `scoop` and `winget` (`%LOCALAPPDATA%\Temp\WinGet`, `%TEMP%\WinGet`, and DesktopAppInstaller `LocalCache`).
- Linux: `homebrew`.

Options layer with precedence `CLI > xtask.toml [clean] > ~/.config/cli-tools.toml [xtask.clean] > defaults`:

```toml
[clean]
enabled = true
days = 7
min_size = "100MB"
warn_size = "25GB"
warn_target_size = "10GB"
include_global = false
disable_defaults = ["ccache"]
skip = ["vendor/sub"]
# Policy for preserving compiled Rust executables: "none", "extract", or "same_dir"
keep_executables = "none"
keep_empty_dir = false

[[clean.paths]]
name = "Local build cache"
path = "build/cache"
days = 3
# Granularity for age checks and deletion: "whole", "children", or "files"
granularity = "whole"
platforms = ["unix"]
```

User-wide defaults, `scan_roots`, `max_depth`, and custom global
`[[xtask.clean.paths]]` live under `[xtask.clean]` in `~/.config/cli-tools.toml`.
A global path must be absolute on the platforms it applies to,
so one config file can list `/Users/...` paths with `platforms = ["macos"]` next to `C:\...` paths for Windows.
A `[[clean.paths]]` entry in `xtask.toml` is absolute or relative to the project root.
On Windows a path with a drive but no root, or with a root but no drive, such as "C:cache" or "/cache", is rejected.

Filesystem roots, the home directory and its ancestors, the project root and its ancestors,
and system directories are never cleaned.
On Windows these include the Windows directory with everything inside it,
`Program Files`, `Program Files (x86)`, `ProgramData`, and the `Users` and `Users\Public` directories.

A file that cannot be removed, such as a running executable or a loaded DLL on Windows,
does not stop the cleanup of the rest of its target.
The summary counts the space that was freed and lists the entries left behind.

## Task file

```toml
[settings]
# Log directory relative to the project root (default: target/xtask-logs)
log_dir = "target/test-logs"
# Default concurrency (default: min(CPUs, 6))
jobs = 6
# Command shown in the re-run hint of a failed task (default: xtask)
rerun_prefix = "./test.sh"
# Project runner that the generic xtask binary hands the run over to, see "Rust builtins"
runner = ["cargo", "run", "--quiet", "--package", "xtask", "--"]
# Group a run without task IDs or group names includes besides the ungrouped tasks
default_group = "test"

# Project flags become command line options. They cannot reuse the generic options.
[flags.all]
short = "a"
help = "Also run static checks and UI tests"
implies = ["web"]

[flags.web]
short = "w"
help = "Run the browser tests"

[flags.show-ui]
short = "u"
help = "Show the simulator window"
requires = ["all"]
platforms = ["macos"]

# Named conditions combine flags with !, &&, ||, and parentheses.
# The built-in conditions macos, linux, windows, unix, ci, and dryrun are always available.
[conditions]
full-web = "web && !ci"

# A scope selected with --scope also selects the scopes it includes.
[scopes.mobile]
includes = ["ios", "android"]

# Task groups list the tasks they run, see "Task groups".
[groups.checks]
help = "Lints and the iOS tests"
tasks = ["cargo-clippy", "ios-tests"]
# Concurrency and fail fast when this group is selected, overriding [settings] but not --jobs
jobs = 4
fail_fast = true

# Environment changes shared by several tasks.
[env_profiles.offline]
set = { SQLX_OFFLINE = "true" }
remove = ["DATABASE_URL"]

# Tasks are tables keyed by task ID, in task file order.
[tasks.cargo-clippy]
label = "Rust lints"
priority = 2                # 1 runs first, larger values later (default: 5)
deps = ["web-deps"]         # must be enabled and pass first
after = ["cargo-fmt"]       # ordering that only applies when both tasks run
locks = ["cargo-target"]    # no other task holding the same lock runs at the same time
scopes = ["rust"]
when = "all"                # condition expression, the task always runs when unset
platforms = ["unix"]        # macos, linux, windows, or unix for both macos and linux, every platform when unset
flags = ["web"]             # flags the commands read through XTASK_FLAG_<NAME>, shown in the help
env_profile = "offline"
env = { RUSTFLAGS = "-Dwarnings" }
require_commands = ["cargo", { name = "cargo-nextest", hint = "Install it with: cargo install --locked cargo-nextest" }]
skip_if_missing = { name = "cargo-clippy", hint = "Install it with: rustup component add clippy" }
notes = ["Shown at the end of the run when the task passes"]
command = ["cargo", "clippy", "--workspace", "--all-targets"]

[tasks.ios-tests]
label = "iOS tests"
when = "macos"
commands = [
    { argv = ["xcodegen", "generate"], cwd = "ios" },
    { argv = ["xcodebuild", "test", "-destination", "id=${IOS_SIMULATOR_ID}"], cwd = "ios", pipe_through = ["xcbeautify"] },
]
```

Tasks can also be written as a `[[tasks]]` array of tables, each with its own `id`.

### Platform specific tasks

`platforms` limits a task to the listed operating systems: `macos`, `linux`, `windows`,
or `unix` for both macOS and Linux.
On other platforms the task is left out, like a task whose `when` condition is off.
Naming the task there is an error,
and so is depending on it through `deps` from a task that does run there.
Flags take the same `platforms` list, and using a flag on another platform is an error.
No entry covers any other operating system, where only the tasks without `platforms` run.

```toml
[tasks.shellcheck]
label = "Shell script lints"
platforms = ["unix"]
command = ["shellcheck", "-x", "build.sh"]

[tasks.msvc-build]
label = "MSVC build"
platforms = ["windows"]
command = ["msbuild", "app.sln"]

[tasks.ios-ui-tests]
label = "iOS UI tests"
platforms = ["macos"]
when = "all"
command = ["bash", "ios-ui-tests.sh"]
```

Several platforms are alternatives, and a task with both `platforms` and `when` needs both to hold.
The platform names are also built-in conditions,
so `platforms = ["macos", "linux"]` with `when = "all"` is the same as `when = "(macos || linux) && all"`,
which is how `xtask list` and the task help show the combined condition.
A builtin that behaves differently per platform can match on `cli_tools_xtask::Platform::current()`.

### Optional tasks

A task that runs a tool not every developer has installed, such as `slb` or `rsorder`,
can skip itself instead of failing when the tool is missing.
`optional = true` checks the program of every command step before the first one runs,
and skips the whole task when one of them is not on `PATH`.
Programs given as a path, such as `./lint.sh`, or through a `${NAME}` variable are not checked.
`skip_if_missing` names one command to check, either `"tool"` or `{ name = "tool", hint = "..." }`,
and also works for builtins, where `optional` is rejected since a builtin has no command steps.

```toml
[tasks.slb]
label = "Semantic line breaks"
optional = true
command = ["slb", "--quiet"]

[tasks.rsorder]
label = "Rust item order"
skip_if_missing = { name = "rsorder", hint = "Install it with: cargo install --locked rsorder" }
command = ["rsorder", "--quiet", "crates"]
```

A skipped optional task does not fail the run, prints a SKIP line with the missing command,
and adds a warning with the hint to the end of the run, after the notes:

```console
Result: 3 passed, 0 failed, 0 blocked, 2 skipped (wall: 12.4s, cumulative: 20.1s, speedup: 1.62x)
Logs:   target/xtask-logs/20261129T120000Z
Warning: Skipped slb, slb not found
Warning: Skipped rsorder, rsorder not found. Install it with: cargo install --locked rsorder
```

Like any skipped task, it blocks the tasks that list it in `deps`, while tasks ordered `after` it still run.
A missing command in `require_commands` fails the task instead, with the hint as its error.

### Task groups

Groups keep separate task sets in one task file, for example the checks and tests in `test`
and the build and install steps in `install`.
Each group lists the IDs of the tasks it runs in `tasks`, so the group shows what it runs.
A task shared by several groups is listed in each of them.
Tasks in no group run only when no group or task ID is named,
so a task file without groups runs every enabled task by default.

```toml
[settings]
default_group = "test"

[groups.test]
help = "Run the checks and tests"
tasks = ["cargo-fmt", "cargo-build", "cargo-nextest"]

[groups.install]
help = "Build and install the binaries"
tasks = ["cargo-build", "copy-binaries"]

[tasks.cargo-fmt]
label = "Formatting"
command = ["cargo", "fmt", "--check"]

[tasks.cargo-build]
label = "Build"
command = ["cargo", "build"]

[tasks.cargo-nextest]
label = "Tests"
deps = ["cargo-build"]
command = ["cargo", "nextest", "run"]

[tasks.copy-binaries]
label = "Copy the binaries"
deps = ["cargo-build"]
command = ["./copy-binaries.sh"]
```

Positional arguments name groups or task IDs, so group names cannot match a task ID or a subcommand.
`xtask install` runs the `install` group, and `xtask test cargo-fmt` runs the `test` group and `cargo-fmt`.
Prerequisites in `deps` join the run whatever their group, while `after` only orders tasks that are both selected.
`--scope` and `when` filter the tasks of the selected groups like any other task.

The `jobs` and `fail_fast` of the selected groups, or of `default_group` when nothing is named,
take precedence over `[settings]` and the user config, and `--jobs` and `--fail-fast` still override them.
When several selected groups set `jobs`, the smallest applies.
`--help` lists the groups with their help text and marks the default group.
It leaves out the project flags, since they belong to specific tasks and groups.
`-h` or `--help` after group names or task IDs shows their own help instead.
A group lists its tasks with their `when` conditions,
followed by the prerequisites they pull in and the group settings under "Notes".
A task shows its groups, prerequisites, and locks under "Details", followed by the commands or builtin it runs.
Both end with the project flags the tasks use:
the flags their `when` conditions name, directly or through `[conditions]`,
the flags they list in `flags`, and the flags that imply one of those.

### Variables

`${NAME}` in arguments and environment values expands to a variable set by an earlier task,
by a builtin, or by a variable provider, and falls back to the process environment.
An argument that is exactly `${NAME}` expands to every value of a list variable as separate arguments.

Command tasks export variables by writing `KEY=VALUE` lines to the file named by `$XTASK_ENV`.
Repeating a key makes a list.
Lines written to `$XTASK_NOTES` are printed at the end of the run.
A task that uses an exported variable should depend on the task that exports it.

Every command also gets `XTASK_ROOT`, `XTASK_LOG_DIR`, `XTASK_TASK_ID`, `XTASK_DRYRUN`,
and `XTASK_FLAG_<NAME>` set to `1` or `0` for each project flag, for example `XTASK_FLAG_SHOW_UI`.
A task whose commands read these variables lists the flags in `flags`, so its help shows them.

## Rust builtins

Setup that is awkward to express as commands can be written in Rust.
A project adds a small binary crate that depends on this library and registers builtins,
which tasks then refer to with `builtin = "<name>"`:

```toml
[dependencies]
cli-tools-xtask = { git = "https://github.com/Esgrove/cli-tools" }
```

```rust
use std::path::Path;
use std::process::ExitCode;

use cli_tools_xtask::{Runner, TaskActionResult, TaskContext};

fn prepare_simulator(context: &TaskContext, log_path: &Path) -> anyhow::Result<TaskActionResult> {
    if context.dry_run {
        context.set_variable("IOS_SIMULATOR_ID", vec!["<simulator>".to_owned()]);
        return Ok(TaskActionResult::DryRun);
    }
    context.log_note(log_path, "Booting simulator")?;
    context.set_variable("IOS_SIMULATOR_ID", vec![boot_simulator()?]);
    Ok(TaskActionResult::Passed)
}

fn main() -> ExitCode {
    Runner::new()
        .builtin("prepare-ios-simulator", prepare_simulator)
        .variable("WEB_TARGETS", |root| list_web_targets(root))
        .run()
}
```

Both command tasks and builtins honor `skip_if_missing` and `require_commands` before executing.
A builtin that skips itself can call `context.add_warning` to explain why at the end of the run.
Those checks are bypassed during `--dryrun`, when builtins still run so they can export placeholder values.
`TaskContext` gives access to the project flags (`context.flag("coverage")`), `--fail-fast`,
shared variables, notes, and `run_logged` for running commands with live output and logging.
List the flags a builtin reads in the `flags` of its tasks, so their help shows them.

`Runner::resolve_task_ids` returns the tasks a command line would run without running them,
so a project's tests can check which tasks its flags enable.

Setting `runner` in `[settings]` to the command that starts
that binary lets the generic `xtask` binary hand the run over to it,
so plain `xtask` works in the project as well.
`xtask list`, help, `--version`, `clean`, and `completion` stay in the generic binary and never start the runner,
so listing the tasks does not wait for the runner to compile.
The listing then shows the tasks as the installed `xtask` reads the task file.
A `cargo run` runner is built with `cargo build` first,
and a spinner names the crates being compiled when the build takes longer than a moment.

## Library layout

- `lib.rs` - The `Runner` builder and the public API
- `delegation.rs` - Handing a run over to the project runner, and building a `cargo run` runner with progress
- `clean/` - Build artifact and cache cleaning
  (`config.rs`, `defaults.rs`, `detectors.rs`, `scanner.rs`, `report.rs`, and `executor.rs`)
- `preset/mod.rs` - Finding the Rust project and merging the built-in Rust and clean tasks into the task file
- `preset/clean.rs` - The universal `cache-check` and `cache-clean` groups and builtins
- `preset/rust.rs` - The built-in Rust task groups, flags, and tasks, each run by a builtin of the same name
- `preset/rust_actions.rs` - What the built-in Rust tasks run,
  from the cargo steps to the version bump, the dependency upgrade, and their commits
- `preset/version_bump.rs` - Bumping the workspace versions and path dependency requirements in the manifests
- `preset/cargo_metadata.rs` - The workspace members, versions, and doc test targets from `cargo metadata`
- `builtin.rs` - The `Builtin` trait for Rust tasks
- `cli.rs` - Generic arguments, project flags added at runtime, and output mode detection
- `help.rs` - The help of the task groups and tasks named before `-h` or `--help`
- `config.rs` - Task file discovery, schema, and validation, including the task groups
- `condition.rs` - The boolean expression parser for `when` and `[conditions]`
- `platform.rs` - The `Platform` a run is on, and the `platforms` entries that select platforms
- `flag_usage.rs` - The project flags a set of tasks uses, shown in the group and task help
- `runner.rs` - Turning the task file into scheduled tasks, variable expansion, and exports
- `selection.rs` - Splitting positional names into groups and task IDs, and choosing the tasks of a run
- `scheduler.rs` - The parallel scheduler and the `TaskContext`
- `process.rs` - Running commands with live output and per-task logs
- `ui/` - The interactive progress view, the line output, and the end of run summary

The interactive view uses `indicatif` with `console` styles,
since `indicatif` templates and terminal handling are built on `console`.

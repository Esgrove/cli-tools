---
name: all-checks
description: Run the complete cli-tools verification suite, fix issues, and report remaining coverage gaps.
argument-hint: "[all|<crate>] [check-only] [coverage] [bench] [additional instructions]"
---

# Run all checks

Run the project's checks, not just a plan or a list of commands.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as the requested scope, mode, and constraints.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.
Default to the whole workspace, fixing issues found by the checks and rerunning affected validation.
`check-only` runs non-autofixing checks and reports issues
without editing tracked source, configuration, lockfiles, or test expectations.
Do not use autofixing commands in check-only mode.
State the selected scope, opt-in tiers, and mode before starting.

## Scope and preparation

Accept these scope selectors, case-insensitively:

- `all`, or no scope: the whole workspace, the separate `fuzz/` workspace, and the root shell scripts.
- A crate directory name under `crates/` (for example `slb` or `common`) narrows checks to `-p cli-tools-<name>`
  or the crate's own package name, as listed in its `Cargo.toml`.
  Also check dependents when a shared crate (`common`, `db`, `media`, `version`, `filefind-common`) changed.

Optional tier flags:

- `coverage`: collect a `cargo-llvm-cov` report.
- `bench`: run the relevant Criterion benchmarks with `cargo bench -- --quick`.

Read root `AGENTS.md`, `README.md`, the READMEs and nested `AGENTS.md` files of the selected crates,
`test.sh`, `xtask.toml`, `.github/workflows/rust.yml`, and `.pre-commit-config.yaml` before running commands.
The current files are authoritative if this checklist becomes stale.

1. Record `git status --short`, the host OS and architecture, and the toolchain versions.
   Check `cargo`, `cargo-nextest`, `cargo-llvm-cov`, `cargo-deny`, `cargo-fuzz` with the nightly toolchain,
   `slb`, `shfmt`, `shellcheck`, and `prek`.
   Preserve existing work.
   Do not stage, commit, or run destructive Git commands.
   Do not clean build directories unless a check requires it.
   Do not silently install global tools, modify local configuration such as `~/.config/cli-tools.toml`,
   or alter toolchain defaults.
2. Check prerequisites before expensive builds, such as the nightly toolchain and `cargo-fuzz` for the fuzz targets.
3. Make a checklist of every applicable tier below.
   Run independent checks separately so one failure does not hide later checks.
   Do not run competing builds in the same workspace concurrently.
   Preserve exit codes when capturing logs (use `set -o pipefail` when piping).
4. Use isolated test runners and temporary directories only.
   Never modify user data, user configuration, or a real filefind index from a test run.
   `./test.sh` runs the non-autofixing xtask test group
   (formatting check, item order check, clippy, nextest, doc tests, and fuzzing).
   `cargo run --bin xtask -- check` formats and applies clippy fixes, so do not use it in `check-only` mode.

## Formatting and shared tooling

Run from the repository root, scoped to the selected area:

- **Rust formatting**: `cargo fmt --all --check` (or `cargo fmt --all` when fixing).
- **Rust item order**: `cargo run --bin rsorder -- -x crates/slb/tests/fixtures crates fuzz`,
  with `-f` added when fixing.
- **Shell scripts**: `shfmt -d` (check-only) or `shfmt -w` (fix), and `shellcheck -x`, on the root `*.sh` files.
- **Semantic line breaks**: `slb` (check-only) or `slb -f` (fix) on touched Markdown and sources,
  including `.agents/commands/` and `.agents/rules/`.
  Record an explicit omission if `slb` is absent.
- **Hooks**: do not use autofixing pre-commit hooks in `check-only` mode.
  In fix mode, run `prek run --all-files` as a final check and review any hook edits before finishing.

## Rust workspace

Autofix steps are skipped in `check-only` mode.

1. Autofix: `cargo clippy --fix --allow-dirty --workspace`
   and `cargo clippy --fix --allow-dirty --workspace --tests`, then `cargo fmt`.
   In `check-only` mode use `cargo fmt --all --check` instead.
2. `cargo clippy --workspace --all-targets -- -Dwarnings`.
3. `cargo build --workspace`, and `cargo check -p filefind-common --no-default-features` as CI does.
4. `cargo test --workspace`
   (or `cargo nextest run --workspace` followed by `cargo test --workspace --doc`, because nextest skips doctests).
5. `cargo deny check` when a `deny.toml` exists. Report it as not configured otherwise.
6. Fuzz targets with `bash fuzz.sh` (or `./test.sh` for the whole test group).
   The script skips fuzzing with a notice when the nightly toolchain or `cargo-fuzz` is missing.
   Report that as blocked, not passed.

Platform-specific code, such as the Windows-only filefind daemon and tray paths,
cannot be fully checked on other hosts.
Report it as unavailable on this host, never as passed.

## Docs

- When CLI arguments changed, confirm the `README.md` usage output matches `cargo run --bin <name> -- -h`
  and that `cli-tools.toml` or `filefind.toml` documents new config options.

## Coverage and benchmarks (when requested)

- `cargo llvm-cov nextest --workspace` for a text report, or `cargo llvm-cov report --html`
  (report at `target/llvm-cov/html/index.html`).
- `cargo bench --bench <suite> -- --quick` for the suites affected by the change.
  `./simd-bench.sh` covers the SIMD kernels.
- `./mutants.sh --diff` (or `./mutants.sh --target <name>`) runs opt-in mutation testing with `cargo-mutants`
  and `.cargo/mutants.toml` on changed lines or named high-value library targets.

## Completion and reporting

Wait for every started check and record its exit status.
Keep passing, failing, blocked, skipped, and diagnostic-only outcomes distinct,
including exact commands and working directories.
Report a check that could not run because of a missing tool or platform as blocked, not passed.
Do not claim validation for another OS or architecture than the one actually checked.

Unless `check-only` was requested, diagnose and fix issues found by the checks with minimal scoped changes.
Use applicable formatters where appropriate, and inspect every autofix carefully.
Rerun failed checks and validation affected by the changes until they pass or a concrete blocker remains.
In `check-only` mode, report findings and suggested fixes without applying them.
Never weaken tests, lints, tolerances, expectations, or assertions to obtain a pass.

Finish with a concise summary of failures first, coverage and benchmark report paths,
validation gaps, the host OS and architecture actually checked,
and a final `git status --short` comparison identifying any unexpected modifications.

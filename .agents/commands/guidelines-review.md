---
name: guidelines-review
description: Apply a lightweight, behavior-preserving cleanup against the project's existing organization and style rules.
argument-hint: "[all|<crate>] [changes|path] [check-only]"
---

# Review and apply project guidelines

Check the selected code against the repository's existing guidelines and make small, justified cleanup edits.
This is lighter than a full correctness review or an all-checks run.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as scope, file selection, and mode.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.
Default to the whole workspace, applying safe fixes.
`check-only` reports without editing.

## Scope

Accept these scope selectors, case-insensitively:

- `all`, or no scope: all first-party code and configuration, including `fuzz/` and the root shell scripts.
- A crate directory name under `crates/`: that crate.

An explicit file or directory narrows that scope.
`changes` limits cleanup to staged, unstaged, and non-ignored untracked changes relative to `HEAD`,
plus nearby declarations that must move together for a coherent cleanup.
Do not infer `changes` from a dirty working tree.
Without a file selection, inspect the selected area as a whole.
A clean `changes` selection is a no-op, not permission for a workspace-wide sweep.
Exclude `target/`, checked-in binaries, `fuzz/corpus`, `fuzz/artifacts`, and `crates/slb/tests/fixtures`.

## Preparation

Read root `AGENTS.md`, the selected crates' `README.md` and nested `AGENTS.md` files,
`.agents/rules/code-organization.md`, and `.agents/rules/comments.md`.
Record `git status --short` before edits.
State the selected scope and whether fixes or `check-only` mode are selected.
Use written rules and existing crate boundaries as authority.
Do not invent conventions or edit rules to fit code.
Preserve unrelated work.
Do not stage, commit, clean build directories, or run destructive Git commands.

## Lightweight checklist

### Organization

- Follow the item ordering in `.agents/rules/code-organization.md`:
  constants and statics, structs public-before-private, enums public-before-private,
  trait and inherent `impl` blocks in type order, public functions, private functions, and `#[cfg(test)]`.
  Within `impl` blocks, put constructors and factories first,
  then public instance methods, public associated functions, private instance methods, and private associated functions.
  Declaration sorting is subordinate to correctness and lifetime or initialization dependencies.
  Run `rsorder` on the selected paths to find order violations, and `rsorder -f` to fix them,
  instead of reordering by hand.
- Keep substantial reusable types in cohesive files without mechanically demanding one type per file.
  Around 1000 lines of non-test code is a signal to inspect concerns,
  not permission for arbitrary splits or tiny new files.
  A split follows concerns, and each new file gets its own `//!` docs.
  Defer large module moves or API redesigns and report them with a concrete reason.
- Shared helpers live in `cli-tools-common`, `cli-tools-db`, `cli-tools-media`, or `cli-tools-version`,
  never in a binary.
  Keep imports at file or module scope and visibility as narrow as possible (`pub(super)` for sibling-only helpers).
- Test modules are separate root-level `#[cfg(test)]` modules with no nesting.
- Prefer small named structs over non-trivial tuples, named constants over magic literals,
  and renaming over meaning-hiding shadowing.
- Each crate has a short `README.md`, and every benchmark imports library code instead of duplicating it.
- Shell scripts live in separate files, never embed inline Python or other script languages, source `common.sh`,
  list both short and long option forms in their help text,
  and have a header comment and a brief doc comment above every function.
  Python helpers live in standalone `.py` files checked with `ruff` and `ty`.

### Style, naming, and documentation

- No plain `unwrap`, no single character variable names, and full names over abbreviations.
- `anyhow` `Result<T>` returns, `clap` derive with a short and a long option for every argument.
- Lint exceptions use `#[expect(..., reason = "...")]` over `#[allow(..., reason = "...")]`.
- Every Rust file starts with `//!` documentation, and structs and functions have docstrings.
  Public library functions have `# Errors` sections where fallible,
  and struct-field and enum-variant docstrings are consistent.
- Semantic line breaks in comments, docstrings, and Markdown, with no trailing comments,
  no dashes or semicolons in prose, and no change-history wording.
  Reformat comments only in code touched by the cleanup and directly related documentation.
- Every `cargo install` invocation in scripts and documentation passes `--locked`.
- Dependency versions live in the root `Cargo.toml`, not duplicated in prose.
- Keep user-facing text, CLI flags, config keys, file formats,
  and public library signatures unchanged in a style-only cleanup.
  Do not redesign user interfaces as part of a guideline pass.
- `README.md` usage output and `cli-tools.toml` match the current CLI arguments.

## Apply safe fixes

Prefer a small coherent batch of mechanical or clearly behavior-preserving edits.
For a broad scope, inventory every selected crate first, then work through bounded batches.
Do not stop after the first file and claim the whole workspace was checked.
If the cleanup cannot fit one pass, report inspected areas and deferred batches explicitly.

Preserve all observable behavior, output formats, file formats, public APIs,
concurrency and persistence behavior, and filesystem safety checks.
Do not refresh snapshots or expected output, widen tolerances, or weaken test assertions during a cosmetic cleanup.

Review every formatter or lint autofix carefully.
Use scoped formatting so unrelated files and pre-existing changes are not rewritten.
In `check-only` mode, do not run autofixing commands.
If a correctness bug, security defect, or risky refactor is discovered,
report it separately instead of silently expanding the task.

## Proportionate verification

After edits, required project validation still applies.
A lightweight review is not an exemption from it.

- **Rust edits**: `cargo fmt`, `cargo clippy --workspace --all-targets -- -Dwarnings`, and `cargo test --workspace`
  (or targeted crate tests plus workspace clippy),
  and `cargo run --bin rsorder -- <paths>` (or with `-f` to fix) on the touched Rust files.
- **Shell edits**: `shfmt -d <paths>` (or `-w`) and `shellcheck -x <paths>`.
- **Prose and comment edits**: `slb` (check-only) or `slb -f` (fix) on touched files when available.
- Escalate to the deeper checks in `.agents/commands/all-checks.md` if a change affects public APIs,
  file handling, persistence formats, concurrency, or SIMD kernels (such a change is not merely cosmetic).

Do not launch the full suite from `.agents/commands/all-checks.md` by default for cosmetic changes.
Never modify user data, user configuration, or a real filefind index.
Report unavailable tools, tests not run, and platform limits honestly.

## Completion

Review the final diff for accidental behavior changes and unrelated formatting churn.
Summarize the scope inspected, guideline categories corrected, checks run,
and remaining violations or risky changes deferred for a full review.
In `check-only` mode, provide concise file and line findings tied to the written rule.
Do not claim a full correctness or security audit from this lighter pass.

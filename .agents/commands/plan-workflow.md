---
name: plan-workflow
description: Create or adjust implementation plans following cli-tools scope, commit, testing, coding guideline, and verification standards. Use whenever Plan Mode is active or when creating, updating, or refining an implementation plan.
argument-hint: "[goal or plan to adjust]"
---

# Plan implementation work

Apply these standards whenever Plan Mode is active, when authoring a new implementation plan,
or when adjusting an existing plan.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as the goal, scope, or plan to adjust.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.

## Creating or adjusting a plan

- When creating a new plan, structure every task, test, commit, and verification step around the rules below.
- When adjusting an existing plan, preserve the requested scope and technical direction
  while adding any missing scope, commit, regression test, coding guideline, or verification steps.
- Keep plans proportional to the task complexity without omitting the required testing, commit, or verification steps.

## Scope

- Plan for the full scope the user asked for.
  Do not infer a narrower scope from the open file, the current directory, or the most recent discussion.
- When a change touches a shared crate (`common`, `db`, `media`, `version`, or `filefind-common`),
  plan checks and tests for every dependent crate it affects.
- Read the agent instructions of every touched project before planning its changes:
  root `AGENTS.md` and the nested `AGENTS.md` of the `filefind-*` crates.

## Task and commit structure

- Structure each subitem or task as one or more logical, self-contained commits.
- Follow `.agents/rules/commit-messages.md` and `.agents/commands/commit.md` for commit splitting and message format.
- Use the crate directory name or area prefix when appropriate (for example `slb:`, `dirmove:`, `common:`, or `docs:`),
  and never use `feat:` or `chore:`.
- Include a concise commit body explaining what changed and why.
- Stage with explicit paths, and do not amend existing commits or push changes unless explicitly asked.

## Bugfix and shortcoming tests

- Whenever a task fixes an identified bug, issue, or shortcoming,
  plan test cases that reproduce the issue before implementing the fix.
- Confirm those tests fail against the existing behavior,
  then verify they pass after the fix to demonstrate the resolution and prevent future regressions.
- Follow the testing conventions in `AGENTS.md` and `.agents/rules/code-organization.md`,
  including separate root-level `#[cfg(test)]` modules with no nesting,
  `TempTree` for directory trees, and turning shrunk property test failures into example unit tests.
- Do not plan implementation-specific expected values or widened tolerances to make divergent results pass.
  When a fix changes fixtures or expected output, regenerate only the affected entries.

## Per-task lightweight verification

- Require lightweight, targeted checks and tests for each task and commit
  rather than deferring all validation to the end.
- Prefer fast scoped checks for the affected crate or files, such as `cargo test -p <package>`,
  targeted `cargo clippy`, `shfmt` and `shellcheck -x` for shell scripts, and `slb` on touched Markdown or sources.
- Require running the repository pre-commit hooks (`prek`, configured in `.pre-commit-config.yaml`) for each commit.

## Coding guidelines

Plan for the repository's organization, style, and documentation conventions from the start
rather than deferring cleanup to the end:

- **Structure and boundaries**: keep shared helpers in `cli-tools-common`, `cli-tools-db`, `cli-tools-media`,
  or `cli-tools-version` instead of binaries,
  keep reusable tool logic in the crate's library and benchmarked code importable from it,
  and keep visibility narrow such as `pub(super)` for sibling-only helpers.
  Treat around 1000 lines of non-test code as a signal to inspect a file's concerns, not a hard limit.
  Follow the Rust item order:
  constants and statics, structs (public before private), enums (public before private),
  trait and inherent `impl` blocks in type order with constructors and factories first,
  then public functions, private functions, and the `#[cfg(test)]` module.
- **Style and APIs**:
  keep clippy pedantic, nursery, and the workspace restriction lints clean,
  use `anyhow::Result<T>` with no plain `unwrap` in production code,
  use descriptive full names with no single-character variables,
  prefer small named structs over non-trivial tuples,
  and give every `clap` CLI argument both a short and a long option.
- **Docs, comments, and config**: start every Rust file with `//!` module docs, add docstrings to structs and functions,
  and describe current behavior rather than change history.
  Use semantic line breaks without trailing comments, dashes, or semicolons in prose,
  and update `README.md` usage output, `cli-tools.toml`, or `filefind.toml` whenever CLI flags or config options change.
- **Guideline check for larger edits**: when a task adds modules, changes public APIs, or refactors existing code,
  include a lightweight guideline pass over the changed files matching `.agents/commands/guidelines-review.md`,
  using `AGENTS.md`, `.agents/rules/code-organization.md`, and `.agents/rules/comments.md` as authority.

## Final full verification

- Always include a final task after all implementation items are complete to run the full applicable checks,
  tests, builds, and lints, following `.agents/commands/all-checks.md`.
- Require fixing any findings, warnings, formatting issues, or test failures surfaced by the full run before finishing.

## Plan checklist

Before presenting or updating a plan, verify that it covers:

- [ ] The full requested scope, with dependent crates checked when shared crates change
- [ ] Each subitem or task maps to one or more logical commits with crate or area prefixes and a concise commit body
- [ ] Every bugfix or shortcoming task writes reproducing tests first, then verifies the fix and prevents regression
- [ ] Each task includes targeted lightweight checks, tests, and pre-commit hooks (`prek`)
- [ ] Implementation tasks explicitly adhere to repository coding and documentation guidelines
- [ ] A final task runs the full applicable checks, tests, builds, and lints and fixes any findings or errors

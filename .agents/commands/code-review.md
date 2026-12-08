---
name: code-review
description: Review workspace correctness, safety, architecture, and tests, optionally limited to one crate.
argument-hint: "[all|<crate>] [changes|base=<ref>] [focus]"
---

# Review the project

Perform an evidence-based code review.
Do not modify code unless the user explicitly requests fixes.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as scope, review target, and focus.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.

## Select scope and target

Default to reviewing the current first-party code across the whole workspace, not just the latest diff.
Do not infer a narrower scope from an open file, current directory, or recent conversation about one area.
Accept these scope selectors, case-insensitively:

- `all`, or no selector: every crate under `crates/`, the `fuzz/` workspace, the root scripts,
  and the workspace manifests.
- A crate directory name under `crates/`:
  that crate, plus the shared crates (`common`, `db`, `media`, `version`, `filefind-common`) only where it uses them.

Shared support is in scope only where it affects the selected area.
Read callers, consumers, and counterpart implementations as needed to establish behavior,
but do not turn a limited review into an unrelated audit of the rest of the workspace.
Exclude build outputs in `target/`, checked-in binaries, and fuzz and slb test data from routine review,
including `fuzz/corpus`, `fuzz/artifacts`, and `crates/slb/tests/fixtures`.
Review dependency manifests, `xtask.toml`, and the example configs when relevant.

An explicit file or directory further narrows the scope.
`changes` selects staged, unstaged, and non-ignored untracked changes relative to `HEAD`.
`base=<ref>` selects branch changes from the merge base of that ref and `HEAD`, plus local changes.
Resolve the named ref without changing branches or fetching unless permitted.
If an explicitly requested ref is missing, ask rather than guessing.
For either diff mode, read the full affected functions and callers and report issues introduced by the changes.
A clean diff is an empty review, not permission to silently audit the whole workspace.
Do not interpolate arbitrary arguments into shell commands.

## Load project guidance

1. Read root `AGENTS.md`, `README.md`, and record `git status --short`.
2. Read the selected crates' `README.md`, the nested `AGENTS.md` of the `filefind-*` crates when selected,
   `fuzz/README.md` for fuzz targets, and the applicable `.agents/rules/` files
   (`code-organization.md`, `comments.md`).
3. When a skill exists for a framework or domain in the selected scope, load it before judging that code.

Use repository instructions as the authority, not personal style preferences.
A focused style and organization cleanup belongs in `.agents/commands/guidelines-review.md`.
Do not invoke specialized Bugbot or security-review agents unless the user explicitly requests that kind of review.

## Review workflow

1. State the interpreted scope, target, and focus before investigating.
   Map the selected crates and their tests so a default whole-workspace review does not become a diff-only review.
2. Inspect implementation, call sites, ownership, invariants, error paths, and the tests that establish the contract.
   Prioritize risky boundaries over mechanically reading repetitive code.
3. Where useful, split independent crates among read-only reviewers with explicit scope and shared contracts.
   Reconcile findings centrally.
   Do not duplicate reports or let reviewers edit the working tree.
4. Validate each candidate finding against the actual API, platform behavior, and existing tests.
   Find a concrete triggering input or sequence and trace it to an observable failure.
   Run a focused existing test or a safe scratch reproduction where practical.
   Distinguish confirmed defects from hypotheses.
   Drop speculative findings instead of padding the report.
5. Run only the checks needed to substantiate findings, using non-autofixing modes and isolated test runners.
   Read `.agents/commands/all-checks.md` for verification commands, but do not run the complete suite by default.
   Missing tools or unavailable platform coverage must be reported as limits, not converted into code defects.

### Project-specific checklist

- **Filesystem safety**: tools that rename, move, or delete files
  (`dirmove`, `dots`, `vres`, `flipdate`, `rxrename`, `qtorrent`, `vconvert`) must handle name collisions,
  dry run modes, symlinks, case-only renames, non-UTF-8 names, and partial failure without losing data.
- **Shared crates**:
  behavior changes in `common`, `db`, `media`, and `filefind-common` are checked against every dependent crate.
  SIMD kernels in `common/src/simd.rs` match the scalar code they replace on every input length and alignment.
- **Prose tooling**: `slb` formatting is idempotent, never alters code, string literals, or fenced blocks,
  and keeps its check and fix pipelines in agreement.
- **External processes and data**: `ffprobe`/`ffmpeg` invocations avoid shell interpolation,
  and the `SQLite` scan cache stays consistent when files change.
  Config parsing for `~/.config/cli-tools.toml` has defaults for every option.
- **Index updates and concurrency**: tools that change files record each completed change as a `PathChange`
  and queue them once per run with `filefind_common::enqueue_default`, never blocking on the index.
  Libraries only report changes, and the shared `SQLite` database
  and `active_locks` leases stay consistent under concurrent tool runs.
- **Tests and isolation**: tests use temporary trees, set `FILEFIND_DB` and `FILEFIND_CONFIG` for binary runs,
  and never touch the user's config, index, or files.
- **Rust safety and style**: no plain `unwrap` or panics in production code, `anyhow` error context,
  clap short and long options for every argument, and clippy pedantic and nursery cleanliness.
- **Architecture and guideline violations**:
  report violations only when they create a concrete maintenance or safety problem.
  Keep cosmetic preferences and broad speculative refactors out of the defect list.

## Report

Put actionable findings first, ordered by severity.
For each finding, give a concise title, repository-relative file and precise line range,
the triggering conditions, the observable consequence, and the evidence or reproduction.
Use priorities consistently: P0 for a release-blocking critical failure, P1 for a high-impact defect,
P2 for a normal defect, and P3 for a low-impact actionable issue.
Do not assign a high priority without explaining the impact and reach.

Then summarize the areas inspected, checks actually run, and remaining coverage gaps or open questions.
If there are no confirmed findings, say so explicitly and still state the review limits.
Do not imply the workspace is bug-free, every platform was tested, or the whole scope was reviewed
when only a subset was inspected.
Verify that the review left existing work unchanged.

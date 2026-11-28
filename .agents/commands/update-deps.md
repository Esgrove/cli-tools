---
name: update-deps
description: Update cli-tools dependencies, then adapt the code to their release notes.
argument-hint: "[dependency|all] [version] [check-only]"
---

# Update dependencies

Move the project to newer dependency releases and adapt the code to what changed.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as the dependency, target version, and options.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.
Without a dependency, or with `all`, refresh every dependency.
A named dependency with a version such as `1.2.0` or `v1.2.0` selects that release.
A named dependency without a version selects its latest release.
`check-only` reports the available updates, the breaking changes, and the code they touch, without editing anything.

The dependencies live in two Cargo workspaces:

- The main workspace: `[workspace.dependencies]` in the root `Cargo.toml` and the root `Cargo.lock`.
  Crates reference these versions with `workspace = true`, and a few crates add target-specific dependencies.
- The separate nightly fuzz workspace: `fuzz/Cargo.toml` and `fuzz/Cargo.lock`.

`rust-version` in `[workspace.package]` sets the minimum toolchain.
Raise it only when an update requires a newer toolchain, and say so in the report.

## Find the releases

1. Read the current versions from the manifests.
2. List the available releases, for example with `cargo outdated`, `cargo search`,
   `gh release list -R <owner>/<repo>`, or crates.io.
   Stop and report if nothing newer than the current versions exists.
3. For each dependency with a major or otherwise breaking update, and for any named dependency,
   read the full notes of every release after the current one up to the target, not only the latest,
   because breaking changes accumulate across skipped releases.
4. Collect the breaking changes, deprecations, renamed or removed APIs, changed default features,
   and new minimum toolchain versions.

## Update the pins and lockfiles

1. Set any named dependency to the target as a full `major.minor.patch` version in `[workspace.dependencies]`,
   and move any pins that must match each other together.
2. For a full refresh, run `cargo run --bin xtask -- update` from the repository root.
   Its update group runs `cargo upgrade --incompatible` and `cargo update` for both workspaces,
   then formatting, clippy, nextest, and doc tests.
   Add `-c` only when the user asks for a commit.
   `cargo upgrade` needs `cargo-edit` (`cargo install --locked cargo-edit`), which `setup-dev.sh` installs.
3. For a single dependency, edit the version by hand, then run `cargo update -p <name>`
   and `cargo update -p <name> --manifest-path fuzz/Cargo.toml` when the fuzz workspace uses it.

Summarize the results for the user:
list every dependency that changed version, and flag any major bump for review.

## Adapt the code

1. Build everything the update touches with `cargo build --workspace --all-targets`
   and `cargo check -p filefind-common --no-default-features`.
   Run `cargo +nightly fuzz build` in `fuzz/` when its dependencies changed.
   Fix each compile error at its cause, following the migration advice in the release notes.
2. Search the code for every API that the notes list as changed, removed, or renamed,
   because not every break is a compile error.
   Behavior changes in defaults, parsing, error types, and I/O can alter how the tools or their tests behave.
   Windows-only dependencies of the filefind daemon and tray cannot be compiled on other hosts,
   so report them as unverified there.
3. Look for improvements the notes make possible, and apply the small ones that are clearly better:
   a new API that replaces a local workaround, a bug fix that makes a workaround unnecessary,
   or a new option that matches an existing custom implementation.
   List larger or debatable improvements for the user instead of doing them.
   Do not change user-visible behavior without asking, and report any such change the update forces.
4. Keep `AGENTS.md` and the READMEs accurate if the update changes what they state.
   Write them as current state, not as a changelog.

## Verify

1. Run the formatter, linter, and tests for every affected crate, following `.agents/commands/all-checks.md`.
   Rerun the benchmarks of affected hot paths with `cargo bench --bench <suite> -- --quick`
   when an update touches SIMD, hashing, regex, or other performance-sensitive dependencies.
2. Do not widen tolerances or edit expectations to make a test pass.
   A failing test after the update is either a real regression or a deliberate upstream change:
   find out which, and report it.

## Report

Do not commit unless the user asks.
When committing, follow `.agents/rules/commit-messages.md`:
a plain lockfile refresh uses the `cargo update` message, and code adaptations get their own crate-prefixed commits.
Summarize:

- the old and new versions of each changed dependency, with major bumps called out,
- each code change and the release note that required it,
- improvements applied and improvements left for the user to decide,
- the verification that ran and its results, and anything that could not run.

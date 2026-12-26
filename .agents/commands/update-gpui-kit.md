---
name: update-gpui-kit
description: Update gpui-kit and its gpui pins, then adapt the filemove window to the release notes.
argument-hint: "[version] [check-only]"
---

# Update gpui-kit

Move the workspace to a new gpui-kit release, then read the release notes and adapt the code that they affect.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as the target version and options.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.
A version such as `1.2.0` or `v1.2.0` selects that release. Without one, use the latest release.
`check-only` reports the available update, the breaking changes, and the code they touch, without editing anything.

Only `crates/filemove-gui` uses gpui-kit.
Use `/update-deps` for every other dependency.

## Find the release

1. Read the current version from `gpui-kit` in the root `Cargo.toml`.
2. List the releases with `gh release list -R longbridge/gpui-kit` and pick the target.
   Stop and report if the target is not newer than the current version.
3. Read the full notes of every release
   after the current one up to the target with `gh release view <tag> -R longbridge/gpui-kit`,
   not only the latest, because breaking changes accumulate across skipped releases.
4. Collect the breaking changes, deprecations, renamed or removed APIs, new default features,
   and the official `gpui` version that each release moves to.

## Update the pins

1. Set `gpui-kit` in the root `[workspace.dependencies]` to the target as a full `major.minor.patch` version.
2. Set the exact `gpui` and `gpui_platform` pins to the `gpui` version that the target gpui-kit depends on.
   The release notes name it, and the `Cargo.toml` of the published crate confirms it.
   Both pins keep their `=` and their `test-support` feature, and always carry the same version.
3. Run `cargo update -p gpui-kit` to refresh `Cargo.lock`.
4. Summarize every crate that changed version, and flag any major bump for review.

## Adapt the code

1. Run `cargo check -p cli-tools-filemove-gui --all-targets --all-features`.
   Fix each compile error at its cause, following the migration advice in the release notes.
2. Search `crates/filemove-gui` for every API that the notes list as changed, removed, or renamed,
   because not every break is a compile error.
   Behavior changes in input handling, focus, popovers, tables, scrollbars, text rendering,
   and accessibility can alter how the window or its tests behave.
3. Look for improvements the notes make possible, and apply the small ones that are clearly better,
   such as a new API that replaces a local workaround.
   List larger or debatable improvements for the user instead of doing them.
4. Keep `crates/filemove-gui/AGENTS.md` accurate if the update changes what it states.
   Write it as current state, not as a changelog.

## Verify

1. Run the tests, clippy, and formatting of `cli-tools-filemove-gui`, with all features,
   since only the `snapshot` feature uses the `gpui` pins directly.
2. Save an image of the window with the `snapshot` feature and check the layout.
3. Do not edit expectations to make a test pass.
   A failing test after the update is either a real regression or a deliberate upstream change.
   Find out which, and report it.

## Report

Do not commit unless the user asks.
Summarize the old and new versions, the crates that changed, each code change and the release note that required it,
the improvements left for the user to decide, and the verification that ran and its results.

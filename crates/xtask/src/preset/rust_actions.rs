//! What the Rust preset tasks run:
//! the cargo steps, the tests, the version bump, the dependency upgrade, and their commits.
//!
//! The tests run with `cargo nextest` when it is installed, followed by the doc tests nextest does not run,
//! and with `cargo test` otherwise.
//! The version bump edits the manifests in `version_bump` and refreshes the lock file.
//! The dependency upgrade runs `cargo upgrade` from cargo-edit, and is skipped with an install hint without it.
//! The commits include only the `Cargo.toml` and `Cargo.lock` files.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};
use cli_tools_common::path_to_slash_string;

use super::cargo_metadata::CargoMetadata;
use super::version_bump::{BumpLevel, bump_workspace};
use crate::process::{CommandSpec, command_exists, run_capture};
use crate::scheduler::{TaskActionResult, TaskContext};

/// Commit message of the version bump when the task file sets none.
pub(super) const DEFAULT_COMMIT_MESSAGE: &str = "Bump version to {version}";

/// Commit message of the dependency update when the task file sets none.
pub(super) const DEFAULT_UPDATE_COMMIT_MESSAGE: &str = "cargo update";

/// Skip reason of the dependency upgrade when `cargo upgrade` is not installed.
const MISSING_CARGO_UPGRADE: &str = "cargo-upgrade not found, updating only within the version requirements. \
                                     Install it with: cargo install --locked cargo-edit";

/// Placeholder in the commit message that is replaced with the new version.
const VERSION_PLACEHOLDER: &str = "{version}";

/// Variable holding the new version after the bump, for `${VERSION}` in later tasks.
const VERSION_VARIABLE: &str = "VERSION";

/// Git pathspecs of every `Cargo.toml` and `Cargo.lock` file below the project root.
const CARGO_FILE_PATHSPECS: &[&str] = &[":(glob)**/Cargo.toml", ":(glob)**/Cargo.lock"];

/// Run `cargo` with each argument list in turn, stopping at the first failure.
pub(super) fn run_cargo_steps(context: &TaskContext, log_path: &Path, steps: &[&[&str]]) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }
    for arguments in steps {
        context.run_logged(
            &CommandSpec::new("cargo", &context.repo_root).args(arguments.iter().copied()),
            log_path,
        )?;
    }
    Ok(TaskActionResult::Passed)
}

/// Run the workspace tests with nextest and the doc tests, or with `cargo test` when nextest is not installed.
pub(super) fn run_tests(context: &TaskContext, log_path: &Path) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }
    let root = &context.repo_root;
    if command_exists("cargo-nextest") {
        context.run_logged(
            &CommandSpec::new("cargo", root).args(["nextest", "run", "--workspace", "--no-tests=pass"]),
            log_path,
        )?;
        if CargoMetadata::load(root)?.has_doc_tests() {
            context.run_logged(
                &CommandSpec::new("cargo", root).args(["test", "--workspace", "--doc"]),
                log_path,
            )?;
        }
    } else {
        context.log_note(log_path, "cargo-nextest not found, running the tests with cargo test")?;
        context.run_logged(&CommandSpec::new("cargo", root).args(["test", "--workspace"]), log_path)?;
    }
    Ok(TaskActionResult::Passed)
}

/// Fail when a `Cargo.toml` or `Cargo.lock` file has uncommitted changes that a later commit would include.
pub(super) fn check_cargo_files_clean(context: &TaskContext, log_path: &Path) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }
    let changed = changed_cargo_files(&context.repo_root)?;
    if !changed.is_empty() {
        bail!("Commit or stash these changes first, so they do not end up in the commit:\n{changed}");
    }
    context.log_note(log_path, "No uncommitted Cargo.toml or Cargo.lock changes")?;
    Ok(TaskActionResult::Passed)
}

/// Bump the version part the flags select, patch by default, and update the workspace packages in the lock file.
///
/// Sets the `VERSION` variable to the new version when the workspace has a single version.
pub(super) fn bump_version(context: &TaskContext, log_path: &Path) -> Result<TaskActionResult> {
    let level = bump_level(&context.flags)?;
    if context.dry_run {
        context.set_variable(VERSION_VARIABLE, vec!["<version>".to_owned()]);
        return Ok(TaskActionResult::DryRun);
    }
    let root = &context.repo_root;
    let metadata = CargoMetadata::load(root)?;
    let old_version = metadata.version();
    for manifest in bump_workspace(&metadata, level)? {
        context.log_note(log_path, &format!("Updated {}", path_to_slash_string(&manifest)))?;
    }
    // Updating only the workspace packages records their new versions and keeps every other dependency locked.
    if Path::new(&metadata.workspace_root).join("Cargo.lock").is_file() {
        context.run_logged(
            &CommandSpec::new("cargo", root).args(["update", "--workspace"]),
            log_path,
        )?;
    }
    let new_version = CargoMetadata::load(root)?.version();
    let level = level.name();
    let note = match (old_version, &new_version) {
        (Some(old_version), Some(new_version)) => {
            format!("Bumped {level} version from {old_version} to {new_version}")
        }
        _ => format!("Bumped {level} version"),
    };
    if let Some(new_version) = new_version {
        context.set_variable(VERSION_VARIABLE, vec![new_version]);
    }
    context.log_note(log_path, &note)?;
    context.add_note(note);
    Ok(TaskActionResult::Passed)
}

/// Upgrade the dependency requirements including incompatible versions with `cargo upgrade --incompatible`.
///
/// Without `cargo upgrade` the task is skipped with an install hint instead of failing,
/// so the lock file update that follows it still runs.
pub(super) fn upgrade_dependencies(context: &TaskContext, log_path: &Path) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }
    if !command_exists("cargo-upgrade") {
        context.log_note(log_path, MISSING_CARGO_UPGRADE)?;
        context.add_warning(MISSING_CARGO_UPGRADE);
        return Ok(TaskActionResult::Skipped(MISSING_CARGO_UPGRADE.to_owned()));
    }
    run_cargo_steps(context, log_path, &[&["upgrade", "--incompatible"]])
}

/// Commit the changed `Cargo.toml` and `Cargo.lock` files with the message from `message_template`,
/// leaving every other change out of the commit.
///
/// A `{version}` placeholder in the message is replaced with the version the bump set, or the workspace version.
pub(super) fn commit_cargo_files(
    context: &TaskContext,
    log_path: &Path,
    message_template: &str,
) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }
    // Re-running the task selector would pull in prerequisite bump/update tasks again,
    // so always replace the default rerun hint with safe recovery guidance first.
    context.set_rerun_hint(
        "Resolve the error and commit the changed Cargo.toml and Cargo.lock files manually without re-running bump",
    );
    let root = &context.repo_root;
    let changed = changed_tracked_cargo_files(root)?;
    if changed.is_empty() {
        return Ok(TaskActionResult::Skipped(
            "No changes in tracked Cargo.toml or Cargo.lock files to commit".to_owned(),
        ));
    }
    let version = match context
        .variable(VERSION_VARIABLE)
        .and_then(|values| values.into_iter().next())
    {
        Some(version) => Some(version),
        None => CargoMetadata::load(root)?.version(),
    };
    let message = commit_message(message_template, version.as_deref())?;
    // Committing the changed paths commits only them, leaving anything else already staged in the index.
    // Naming the files instead of the glob pathspecs keeps git from failing on a pattern that matches no tracked file,
    // such as an untracked or ignored Cargo.lock.
    let commit_spec = CommandSpec::new("git", root)
        .args(["commit", "--message", message.as_str(), "--"])
        .args(changed.iter().map(String::as_str));
    context.set_rerun_hint(commit_spec.display_line());
    context.run_logged(&commit_spec, log_path)?;
    context.add_note(format!("Committed: {message}"));
    Ok(TaskActionResult::Passed)
}

/// The version part the `major`, `minor`, and `patch` flags select, patch when none is on.
///
/// # Errors
///
/// Returns an error when more than one of the flags is on.
fn bump_level(flags: &BTreeMap<String, bool>) -> Result<BumpLevel> {
    let selected: Vec<BumpLevel> = [BumpLevel::Major, BumpLevel::Minor, BumpLevel::Patch]
        .into_iter()
        .filter(|level| flags.get(level.name()).copied().unwrap_or(false))
        .collect();
    match selected.as_slice() {
        [] => Ok(BumpLevel::Patch),
        [level] => Ok(*level),
        _ => bail!(
            "Choose only one of major, minor, and patch, got: {}",
            selected.iter().map(|level| level.name()).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// The commit message with `{version}` replaced by `version`.
///
/// # Errors
///
/// Returns an error when the message uses `{version}` but the workspace has no single version.
fn commit_message(template: &str, version: Option<&str>) -> Result<String> {
    if !template.contains(VERSION_PLACEHOLDER) {
        return Ok(template.to_owned());
    }
    let Some(version) = version else {
        bail!(
            "The workspace members have different versions, so the commit message cannot use {VERSION_PLACEHOLDER}. \
             Set rust_preset.commit_message in xtask.toml to a message without it."
        );
    };
    Ok(template.replace(VERSION_PLACEHOLDER, version))
}

/// The changed tracked `Cargo.toml` and `Cargo.lock` files below `root`, staged or not, relative to `root`.
///
/// Untracked files are left out, since a pathspec commit can only include files git already knows.
fn changed_tracked_cargo_files(root: &Path) -> Result<Vec<String>> {
    let spec = CommandSpec::new("git", root)
        .args(["diff", "--name-only", "--relative", "-z", "HEAD", "--"])
        .args(CARGO_FILE_PATHSPECS.iter().copied());
    let output = run_capture(&spec)?;
    if !output.success {
        bail!("git diff failed: {}", output.stderr.trim());
    }
    Ok(parse_null_separated_paths(&output.stdout))
}

/// The paths of NUL separated `git diff --name-only -z` output.
fn parse_null_separated_paths(output: &str) -> Vec<String> {
    output
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// The `git status --porcelain` lines of the changed `Cargo.toml` and `Cargo.lock` files below `root`.
fn changed_cargo_files(root: &Path) -> Result<String> {
    let spec = CommandSpec::new("git", root)
        .args(["status", "--porcelain", "--"])
        .args(CARGO_FILE_PATHSPECS.iter().copied());
    let output = run_capture(&spec)?;
    if !output.success {
        bail!("git status failed: {}", output.stderr.trim());
    }
    Ok(output.stdout.trim_end().to_owned())
}

#[cfg(test)]
mod test_bump_level {
    use super::*;

    fn flags(enabled: &[&str]) -> BTreeMap<String, bool> {
        ["major", "minor", "patch"]
            .into_iter()
            .map(|level| (level.to_owned(), enabled.contains(&level)))
            .collect()
    }

    #[test]
    fn defaults_to_patch() {
        assert_eq!(bump_level(&flags(&[])).unwrap(), BumpLevel::Patch);
        assert_eq!(bump_level(&BTreeMap::new()).unwrap(), BumpLevel::Patch);
    }

    #[test]
    fn uses_the_selected_part() {
        assert_eq!(bump_level(&flags(&["major"])).unwrap(), BumpLevel::Major);
        assert_eq!(bump_level(&flags(&["minor"])).unwrap(), BumpLevel::Minor);
        assert_eq!(bump_level(&flags(&["patch"])).unwrap(), BumpLevel::Patch);
    }

    #[test]
    fn rejects_several_parts() {
        let error = bump_level(&flags(&["major", "minor"])).unwrap_err();
        assert!(error.to_string().contains("major, minor"));
    }
}

#[cfg(test)]
mod test_commit_message {
    use super::*;

    #[test]
    fn replaces_the_version_placeholder() {
        assert_eq!(
            commit_message("build: bump version to {version}", Some("1.2.3")).unwrap(),
            "build: bump version to 1.2.3"
        );
    }

    #[test]
    fn keeps_a_message_without_placeholder() {
        assert_eq!(commit_message("Bump versions", None).unwrap(), "Bump versions");
    }

    #[test]
    fn fails_without_a_single_version() {
        assert!(commit_message(DEFAULT_COMMIT_MESSAGE, None).is_err());
    }
}

#[cfg(test)]
mod test_null_separated_paths {
    use super::*;

    #[test]
    fn splits_paths_and_drops_the_trailing_separator() {
        assert_eq!(
            parse_null_separated_paths("Cargo.lock\0crates/a b/Cargo.toml\0"),
            ["Cargo.lock", "crates/a b/Cargo.toml"]
        );
    }

    #[test]
    fn empty_output_has_no_paths() {
        assert_eq!(parse_null_separated_paths(""), [] as [std::string::String; 0]);
    }
}

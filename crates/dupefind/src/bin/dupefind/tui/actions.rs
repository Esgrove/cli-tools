//! Applying the decided group actions: keeping, renaming, and deleting files under active locks,
//! with identity checks that refuse to touch files that changed since they were reviewed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use itertools::Itertools;

use cli_tools_common::{OverwritePolicy, PathChange, RegularFileIdentity, RenameOutcome, print_yellow};
use cli_tools_db::locks::{ActiveLockStore, FileLockGuard, OptionalAcquireOutcome, try_acquire_optional};
use cli_tools_dupefind::{DupeFileInfo, DuplicateGroup};

use super::state::DuplicateAction;

/// An action to apply to a specific duplicate group.
#[derive(Debug)]
pub(super) struct GroupAction {
    /// Index of the duplicate group this action applies to.
    pub(super) group_index: usize,
    /// The action to perform on the group.
    pub(super) action: DuplicateAction,
}

/// Result of attempting to acquire an active cross-tool lock for a TUI file operation.
pub(super) enum LockAttempt {
    /// Proceed with the operation while holding the optional active lock guard.
    Proceed(Option<FileLockGuard>),
    /// Skip the operation because another live process holds the lock.
    Locked,
}

/// Capture no-follow regular-file identities for every candidate before interactive review begins.
pub(super) fn capture_reviewed_identities(duplicates: &[DuplicateGroup]) -> HashMap<PathBuf, RegularFileIdentity> {
    let mut identities = HashMap::new();
    for group in duplicates {
        for file in &group.files {
            if let Ok(identity) = RegularFileIdentity::capture(&file.path) {
                identities.insert(file.path.clone(), identity);
            }
        }
    }
    identities
}

/// Apply all collected actions, moving verified regular files to the trash when possible.
pub(super) fn apply_actions(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
) -> anyhow::Result<()> {
    let mut changes = Vec::new();
    let result = apply_actions_with_identities(
        duplicates,
        actions,
        reviewed_identities,
        &cli_tools_common::trash_or_delete_file,
        &mut changes,
    );
    if !cfg!(test) {
        for warning in filefind_common::enqueue_default(&changes) {
            print_yellow!("Could not update the filefind index: {warning}");
        }
    }
    result
}

/// Apply all collected actions, capturing current identities and removing files with `delete_file`.
#[cfg(test)]
pub(super) fn apply_actions_with(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let reviewed_identities = capture_reviewed_identities(duplicates);
    apply_actions_with_identities(duplicates, actions, &reviewed_identities, delete_file, changes)
}

/// Apply all collected actions using pre-captured `reviewed_identities` and `delete_file`.
///
/// Failures on one group are recorded and reported without aborting remaining groups.
/// Completed renames and deletions are appended to `changes`.
pub(super) fn apply_actions_with_identities(
    duplicates: &[DuplicateGroup],
    actions: &[GroupAction],
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let actionable: Vec<&GroupAction> = actions
        .iter()
        .filter(|group_action| !matches!(group_action.action, DuplicateAction::Skip | DuplicateAction::Quit))
        .collect();
    let total = actionable.len();

    let lock_store = if cfg!(test) {
        None
    } else {
        ActiveLockStore::open_default_optional("dupefind")?
    };
    let mut scan_cache = if cfg!(test) {
        None
    } else {
        cli_tools_media::scan_cache::ScanCache::open_default_optional()?
    };

    let mut errors: Vec<String> = Vec::new();
    for (number, group_action) in actionable.into_iter().enumerate() {
        let Some(group) = duplicates.get(group_action.group_index) else {
            errors.push(format!(
                "Duplicate group index {} is out of bounds",
                group_action.group_index
            ));
            continue;
        };
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        println!(
            "{}",
            colored::Colorize::bold(colored::Colorize::white(
                format!("── Group {}/{total} ──", number + 1).as_str()
            ))
        );

        let result = apply_single_group_action(
            &sorted_files,
            &group_action.action,
            reviewed_identities,
            delete_file,
            lock_store.as_ref(),
            scan_cache.as_mut(),
            changes,
        );
        if let Err(error) = result {
            cli_tools_common::print_error!("{error}");
            errors.push(error.to_string());
        }
    }

    if !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    Ok(())
}

/// Apply one group's decision, respecting active cross-tool locks and updating `ScanCache`.
pub(super) fn apply_single_group_action(
    sorted_files: &[&DupeFileInfo],
    action: &DuplicateAction,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    mut scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    match action {
        DuplicateAction::Keep { keep_index, new_name } => {
            let keep_file = sorted_files
                .get(*keep_index)
                .copied()
                .context("Selected file to keep is unavailable")?;
            let keep_path = &keep_file.path;
            let expected_keep_identity = reviewed_identities.get(keep_path).copied().ok_or_else(|| {
                anyhow::anyhow!(
                    "Selected file to keep could not be verified from review: {}",
                    keep_path.display()
                )
            })?;
            verify_keeper_identity(keep_path, expected_keep_identity)?;

            let mut others: Vec<&DupeFileInfo> = sorted_files
                .iter()
                .enumerate()
                .filter(|(index, file)| *index != *keep_index && !same_location(&file.path, keep_path))
                .map(|(_, file)| *file)
                .collect();

            let rename_target = match new_name {
                Some(new_stem) => {
                    let candidate = build_renamed_path(keep_path, new_stem, &keep_file.extension)?;
                    (candidate != *keep_path).then_some(candidate)
                }
                None => None,
            };
            let occupant_position = rename_target
                .as_ref()
                .and_then(|new_path| others.iter().position(|file| same_location(&file.path, new_path)));

            let mut lock_paths = vec![keep_path.clone()];
            if let Some(ref new_path) = rename_target {
                lock_paths.push(new_path.clone());
                if let Some(position) = occupant_position
                    && let Some(occupant) = others.get(position)
                {
                    lock_paths.push(occupant.path.clone());
                }
            }
            let lock_operation = if rename_target.is_some() { "rename" } else { "keep" };
            let _keep_guard = match acquire_lock(lock_store, &lock_paths, lock_operation, keep_path) {
                LockAttempt::Proceed(guard) => guard,
                LockAttempt::Locked => return Ok(()),
            };

            verify_keeper_identity(keep_path, expected_keep_identity)?;
            let mut current_keep_path = keep_path.clone();

            if let Some(new_path) = rename_target {
                let mut can_rename = true;
                if let Some(position) = occupant_position {
                    let occupant = others.remove(position);
                    // The occupant path is already held by `_keep_guard`, so do not re-acquire here.
                    if !delete_duplicate(
                        &occupant.path,
                        reviewed_identities,
                        delete_file,
                        None,
                        scan_cache.as_deref_mut(),
                        changes,
                    ) {
                        print_yellow!("Keeping original name since {} still exists", new_path.display());
                        can_rename = false;
                    }
                }
                if can_rename {
                    verify_keeper_identity(keep_path, expected_keep_identity)?;
                    if rename_file(keep_path, &new_path)? {
                        changes.push(PathChange::moved_file(keep_path, &new_path));
                        if let Some(cache) = scan_cache.as_deref_mut() {
                            let _ = cache.move_cached_path(keep_path, &new_path);
                        }
                        current_keep_path = new_path;
                    }
                }
            }

            delete_all(
                &others,
                &current_keep_path,
                expected_keep_identity,
                reviewed_identities,
                delete_file,
                lock_store,
                scan_cache,
                changes,
            )?;
        }
        DuplicateAction::RenameOnly { rename_index, new_name } => {
            apply_rename_only_action(sorted_files, *rename_index, new_name, lock_store, scan_cache, changes)?;
        }
        DuplicateAction::Skip | DuplicateAction::Quit => unreachable!(),
    }
    Ok(())
}

/// Verify that the selected keeper at `path` is still the exact regular file captured before review.
pub(super) fn verify_keeper_identity(path: &Path, expected: RegularFileIdentity) -> anyhow::Result<()> {
    let current = RegularFileIdentity::capture(path)
        .with_context(|| format!("Cannot verify selected file to keep: {}", path.display()))?;
    anyhow::ensure!(
        current == expected,
        "Selected file to keep changed since review: {}",
        path.display()
    );
    Ok(())
}

/// Rename one selected duplicate file without deleting any other files in its group.
pub(super) fn apply_rename_only_action(
    sorted_files: &[&DupeFileInfo],
    rename_index: usize,
    new_name: &str,
    lock_store: Option<&ActiveLockStore>,
    scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    let file_to_rename = sorted_files
        .get(rename_index)
        .copied()
        .context("Selected file to rename is unavailable")?;
    let new_path = build_renamed_path(&file_to_rename.path, new_name, &file_to_rename.extension)?;

    if new_path != file_to_rename.path {
        let _rename_guard = match acquire_lock(
            lock_store,
            &[file_to_rename.path.clone(), new_path.clone()],
            "rename",
            &file_to_rename.path,
        ) {
            LockAttempt::Proceed(guard) => guard,
            LockAttempt::Locked => return Ok(()),
        };
        if rename_file(&file_to_rename.path, &new_path)? {
            changes.push(PathChange::moved_file(&file_to_rename.path, &new_path));
            if let Some(cache) = scan_cache {
                let _ = cache.move_cached_path(&file_to_rename.path, &new_path);
            }
        }
    }
    Ok(())
}

/// Build a validated sibling destination path for a TUI rename.
///
/// Rejects path traversal and separators, and on Windows every name the file system would refuse or alter,
/// so the recorded path change always names the file that exists afterwards.
pub(super) fn build_renamed_path(original: &Path, new_stem: &str, extension: &str) -> anyhow::Result<PathBuf> {
    let trimmed = new_stem.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        anyhow::bail!("Invalid rename target '{new_stem}': must be a single filename without path separators");
    }
    let file_name = if extension.is_empty() {
        trimmed.to_string()
    } else {
        format!("{trimmed}.{extension}")
    };
    if let Some(problem) = cli_tools_common::file_name_problem(&file_name) {
        anyhow::bail!("Invalid rename target '{file_name}': the name {problem}");
    }
    Ok(original.with_file_name(file_name))
}

/// Rename a file without replacing a different existing file, printing the change.
pub(super) fn rename_file(source: &Path, target: &Path) -> anyhow::Result<bool> {
    println!("{}", colored::Colorize::cyan("Rename:"));
    cli_tools_common::show_diff(
        &cli_tools_common::path_to_string_relative(source),
        &cli_tools_common::path_to_string_relative(target),
    );
    let outcome = cli_tools_common::safe_rename(source, target, OverwritePolicy::Skip)
        .with_context(|| format!("Failed to rename {}", source.display()))?;
    if outcome == RenameOutcome::SkippedExisting {
        print_yellow!("Skipping rename, file already exists: {}", target.display());
        return Ok(false);
    }
    Ok(true)
}

/// Delete every given file, revalidating the keeper before each disposal and stopping if it changed.
#[expect(
    clippy::too_many_arguments,
    reason = "group deletion threads keeper verification, reviewed identities, lock store, cache, and recorded changes"
)]
pub(super) fn delete_all(
    files: &[&DupeFileInfo],
    keep_path: &Path,
    expected_keep_identity: RegularFileIdentity,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    mut scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> anyhow::Result<()> {
    for file in files {
        verify_keeper_identity(keep_path, expected_keep_identity)?;
        delete_duplicate(
            &file.path,
            reviewed_identities,
            delete_file,
            lock_store,
            scan_cache.as_deref_mut(),
            changes,
        );
    }
    Ok(())
}

/// Delete one duplicate file after verifying its reviewed regular-file identity under the active lock.
pub(super) fn delete_duplicate(
    path: &Path,
    reviewed_identities: &HashMap<PathBuf, RegularFileIdentity>,
    delete_file: &dyn Fn(&Path) -> std::io::Result<()>,
    lock_store: Option<&ActiveLockStore>,
    scan_cache: Option<&mut cli_tools_media::scan_cache::ScanCache>,
    changes: &mut Vec<PathChange>,
) -> bool {
    let _delete_guard = match acquire_lock(lock_store, &[path.to_path_buf()], "delete", path) {
        LockAttempt::Proceed(guard) => guard,
        LockAttempt::Locked => return false,
    };
    let Some(&expected_identity) = reviewed_identities.get(path) else {
        print_yellow!(
            "Skipping {}: regular-file identity could not be verified from review",
            path.display()
        );
        return false;
    };
    // Network paths are deleted directly since trash doesn't work there
    if cli_tools_common::is_network_path(path) {
        println!("{}: {}", colored::Colorize::red("Delete"), path.display());
    } else {
        println!("{}: {}", colored::Colorize::yellow("Trash"), path.display());
    }
    if let Err(error) = cli_tools_common::dispose_verified_regular_file_with(path, expected_identity, delete_file) {
        print_yellow!("Failed to delete {}: {error}", path.display());
        return false;
    }
    changes.push(PathChange::removed_file(path));
    if let Some(cache) = scan_cache {
        let _ = cache.remove_cached_path(path);
    }
    true
}

/// Acquire a cross-tool active lock for `paths`, skipping on contention or lock-store errors.
pub(super) fn acquire_lock(
    lock_store: Option<&ActiveLockStore>,
    paths: &[PathBuf],
    operation: &str,
    display_path: &Path,
) -> LockAttempt {
    match try_acquire_optional(lock_store, paths, operation) {
        Ok(OptionalAcquireOutcome::Disabled) => LockAttempt::Proceed(None),
        Ok(OptionalAcquireOutcome::Acquired(guard)) => LockAttempt::Proceed(Some(guard)),
        Ok(OptionalAcquireOutcome::AlreadyLocked(holder)) => {
            print_yellow!(
                "Skipping locked file (held by {} pid {}): {}",
                holder.tool,
                holder.pid,
                display_path.display()
            );
            LockAttempt::Locked
        }
        Err(error) => {
            cli_tools_common::print_error!(
                "Skipping {} because active lock could not be acquired: {error:#}",
                display_path.display()
            );
            LockAttempt::Locked
        }
    }
}

/// Check whether two paths name the same location, resolving case and links.
///
/// Hard links to the same data are separate names, so they do not count as the same location.
pub(super) fn same_location(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Return whether any ancestor directory component of `path` is named `Duplicates`.
pub(super) fn is_in_duplicates_directory(path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        parent.components().any(|component| {
            component
                .as_os_str()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("Duplicates"))
        })
    })
}

#[cfg(test)]
mod test_apply_actions {
    use super::*;
    use crate::tui::test_helpers::*;

    /// Temporary directory holding one file per given name.
    fn group_in(directory: &std::path::Path, names: &[&str]) -> DuplicateGroup {
        let files = names
            .iter()
            .map(|name| {
                let path = directory.join(name);
                std::fs::write(&path, b"content").expect("file should be written");
                file(&path.to_string_lossy())
            })
            .collect();
        DuplicateGroup::new("movie".to_string(), files)
    }

    #[test]
    fn skip_and_quit_actions_do_nothing() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![
            GroupAction {
                group_index: 0,
                action: DuplicateAction::Skip,
            },
            GroupAction {
                group_index: 0,
                action: DuplicateAction::Quit,
            },
        ];

        apply_actions(&[group], &actions, &HashMap::new()).expect("skipped groups should succeed");

        assert!(directory.path().join("movie.mp4").is_file(), "nothing should change");
    }

    #[test]
    fn rename_only_renames_the_selected_file() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "better.name".to_string(),
            },
        }];

        apply_actions(&[group], &actions, &HashMap::new()).expect("the rename should succeed");

        assert!(directory.path().join("better.name.mp4").is_file());
        assert!(!directory.path().join("movie.mp4").exists());
    }

    #[test]
    fn a_rename_to_the_same_name_is_a_no_op() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "movie".to_string(),
            },
        }];

        apply_actions(&[group], &actions, &HashMap::new()).expect("the rename should succeed");

        assert!(directory.path().join("movie.mp4").is_file());
    }

    #[test]
    fn keeping_the_only_file_renames_it_without_deleting_anything() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("kept".to_string()),
            },
        }];

        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_actions(&[group], &actions, &identities).expect("the rename should succeed");

        assert!(directory.path().join("kept.mp4").is_file());
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("directory should be readable")
                .count(),
            1
        );
    }

    #[test]
    fn keeping_the_only_file_without_a_new_name_changes_nothing() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];

        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_actions(&[group], &actions, &identities).expect("the action should succeed");

        assert!(directory.path().join("movie.mp4").is_file());
    }

    #[test]
    fn a_group_index_outside_the_list_is_an_error() {
        let actions = vec![GroupAction {
            group_index: 7,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "name".to_string(),
            },
        }];

        let error = apply_actions(&[], &actions, &HashMap::new()).expect_err("an unknown group should fail");

        assert!(error.to_string().contains("out of bounds"), "{error}");
    }

    #[test]
    fn a_file_index_outside_the_group_is_an_error() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_in(directory.path(), &["movie.mp4"]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 5,
                new_name: "name".to_string(),
            },
        }];

        let error = apply_actions(&[group], &actions, &HashMap::new()).expect_err("an unknown file should fail");

        assert!(error.to_string().contains("unavailable"), "{error}");
    }

    /// Group of files written with the given contents.
    fn group_with_contents(directory: &std::path::Path, files: &[(&str, &str)]) -> DuplicateGroup {
        let files = files
            .iter()
            .map(|(name, content)| {
                let path = directory.join(name);
                std::fs::write(&path, content).expect("file should be written");
                file(&path.to_string_lossy())
            })
            .collect();
        DuplicateGroup::new("movie".to_string(), files)
    }

    /// Delete files directly so tests never touch the system trash.
    fn remove_file(path: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }

    /// Read a file in the directory, or `None` when it does not exist.
    fn read(directory: &std::path::Path, name: &str) -> Option<String> {
        std::fs::read_to_string(directory.join(name)).ok()
    }

    #[test]
    fn missing_keeper_does_not_delete_remaining_copies() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let group = group_with_contents(tree.path(), &[("a.mp4", "VIDEO"), ("b.mp4", "VIDEO")]);
        let actions = [GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];
        std::fs::remove_file(tree.join("a.mp4")).unwrap();

        let result = apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new());

        assert_eq!(tree.files(), ["b.mp4"], "the remaining copy should not be deleted");
        assert_eq!(tree.read("b.mp4"), "VIDEO");
        assert!(result.unwrap_err().to_string().contains("a.mp4"));
    }

    #[test]
    fn directory_replacing_keeper_does_not_delete_rename_target() {
        let tree = cli_tools_common::test_support::TempTree::new();
        let group = group_with_contents(tree.path(), &[("a.mp4", "VIDEO"), ("b.mp4", "VIDEO")]);
        let actions = [GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
        }];
        std::fs::remove_file(tree.join("a.mp4")).unwrap();
        tree.dir("a.mp4");

        let result = apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new());

        assert_eq!(tree.files(), ["b.mp4"], "the rename target should not be deleted");
        assert_eq!(tree.read("b.mp4"), "VIDEO");
        assert!(tree.join("a.mp4").is_dir());
        assert!(result.unwrap_err().to_string().contains("a.mp4"));
    }

    #[test]
    fn keep_and_rename_onto_another_group_member_keeps_the_kept_content() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("Movie.1080p.mkv", "KEEP"), ("Movie.mkv", "OTHER")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("Movie".to_string()),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "Movie.mkv").as_deref(), Some("KEEP"));
        assert_eq!(read(directory.path(), "Movie.1080p.mkv"), None);
    }

    #[test]
    fn keep_and_rename_onto_an_unrelated_file_keeps_that_file() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        std::fs::write(directory.path().join("c.mp4"), "UNRELATED").expect("file should be written");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("c".to_string()),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "c.mp4").as_deref(), Some("UNRELATED"));
        assert_eq!(read(directory.path(), "a.mp4").as_deref(), Some("A"));
        assert_eq!(read(directory.path(), "b.mp4"), None);
    }

    #[test]
    fn keep_with_rename_reports_the_rename_and_the_deletions() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(
            directory.path(),
            &[
                ("Movie.1080p.mkv", "KEEP"),
                ("Movie.720p.mkv", "OTHER"),
                ("Movie.mp4", "THIRD"),
            ],
        );
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("Movie".to_string()),
            },
        }];
        let mut changes = Vec::new();

        apply_actions_with(&[group], &actions, &remove_file, &mut changes).expect("the action should succeed");

        assert_eq!(
            changes,
            vec![
                PathChange::moved_file(
                    directory.path().join("Movie.1080p.mkv"),
                    directory.path().join("Movie.mkv")
                ),
                PathChange::removed_file(directory.path().join("Movie.720p.mkv")),
                PathChange::removed_file(directory.path().join("Movie.mp4")),
            ]
        );
    }

    #[test]
    fn rename_only_reports_the_rename() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "c".to_string(),
            },
        }];
        let mut changes = Vec::new();

        apply_actions_with(&[group], &actions, &remove_file, &mut changes).expect("the action should succeed");

        assert_eq!(
            changes,
            vec![PathChange::moved_file(
                directory.path().join("a.mp4"),
                directory.path().join("c.mp4")
            )]
        );
    }

    #[test]
    fn skipped_renames_and_failed_deletions_are_not_reported() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "b".to_string(),
            },
        }];
        let mut changes = Vec::new();
        let fail_delete = |_: &std::path::Path| -> std::io::Result<()> { Err(std::io::Error::other("refused")) };

        apply_actions_with(std::slice::from_ref(&group), &actions, &remove_file, &mut changes)
            .expect("the action should succeed");
        let keep = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }];
        apply_actions_with(&[group], &keep, &fail_delete, &mut changes).expect("the action should succeed");

        assert_eq!(changes, Vec::new());
    }

    #[test]
    fn build_renamed_path_rejects_path_traversal_and_handles_empty_extension() {
        let original = Path::new("/videos/show/clip.mp4");
        assert!(build_renamed_path(original, "../escape", "mp4").is_err());
        assert!(build_renamed_path(original, "sub/clip", "mp4").is_err());
        assert!(build_renamed_path(original, "..", "mp4").is_err());
        assert!(build_renamed_path(original, "  ", "mp4").is_err());
        assert_eq!(
            build_renamed_path(Path::new("/videos/clip"), "renamed", "").expect("empty ext"),
            PathBuf::from("/videos/renamed")
        );
    }

    #[test]
    fn build_renamed_path_rejects_names_windows_cannot_create() {
        let original = Path::new("/videos/show/clip.mp4");
        for stem in ["a:b", "what?", "star*", "nul"] {
            assert_eq!(
                build_renamed_path(original, stem, "mp4").is_err(),
                cfg!(windows),
                "{stem}"
            );
        }
        assert_eq!(
            build_renamed_path(Path::new("/videos/clip"), "name.", "").is_err(),
            cfg!(windows)
        );
        assert_eq!(
            build_renamed_path(original, "name.", "mp4").expect("the extension follows the dot"),
            PathBuf::from("/videos/show/name..mp4")
        );
    }

    #[test]
    fn rename_only_onto_an_existing_file_keeps_both_files() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let group = group_with_contents(directory.path(), &[("a.mp4", "A"), ("b.mp4", "B")]);
        let actions = vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::RenameOnly {
                rename_index: 0,
                new_name: "b".to_string(),
            },
        }];

        apply_actions_with(&[group], &actions, &remove_file, &mut Vec::new()).expect("the action should succeed");

        assert_eq!(read(directory.path(), "a.mp4").as_deref(), Some("A"));
        assert_eq!(read(directory.path(), "b.mp4").as_deref(), Some("B"));
    }
}

#[cfg(test)]
mod test_tui_locking {
    use std::cell::Cell;

    use cli_tools_db::locks::ActiveLockStore;

    use super::*;

    #[test]
    fn delete_duplicate_holds_active_lock_during_deletion() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let db_path = directory.path().join("cli-tools.db");
        let kept = directory.path().join("keep.1080p.mp4");
        let victim = directory.path().join("victim.720p.mp4");
        std::fs::write(&kept, b"keep").unwrap();
        std::fs::write(&victim, b"victim").unwrap();

        let dupefind_store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        let observer_store = ActiveLockStore::open_at(db_path, "vconvert").unwrap();

        let files = [
            DupeFileInfo::new(kept, "mp4".to_string()),
            DupeFileInfo::new(victim.clone(), "mp4".to_string()),
        ];
        let identities = capture_reviewed_identities(&[DuplicateGroup::new("movie".to_string(), files.to_vec())]);
        let sorted_files: Vec<&DupeFileInfo> = files.iter().collect();
        let lock_held_during_delete = Cell::new(false);
        let delete_fn = |path: &Path| -> std::io::Result<()> {
            let locked = observer_store
                .is_locked_by_other(&victim)
                .ok()
                .flatten()
                .is_some_and(|holder| holder.tool == "dupefind");
            lock_held_during_delete.set(locked);
            std::fs::remove_file(path)
        };
        let mut changes = Vec::new();

        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &delete_fn,
            Some(&dupefind_store),
            None,
            &mut changes,
        )
        .expect("keep action should succeed");

        assert!(
            lock_held_during_delete.get(),
            "dupefind must hold an active lock on the file while deleting it"
        );
        assert!(
            observer_store.is_locked_by_other(&victim).unwrap().is_none(),
            "active lock must be released after deletion finishes"
        );
    }

    #[test]
    fn keep_with_rename_onto_occupant_holds_lock_without_self_blocking() {
        let directory = tempfile::TempDir::new().expect("temporary directory");
        let db_path = directory.path().join("cli-tools.db");
        let kept = directory.path().join("a.mp4");
        let occupant = directory.path().join("b.mp4");
        std::fs::write(&kept, b"A").unwrap();
        std::fs::write(&occupant, b"B").unwrap();

        let dupefind_store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        let observer_store = ActiveLockStore::open_at(db_path, "vconvert").unwrap();

        let files = [
            DupeFileInfo::new(kept.clone(), "mp4".to_string()),
            DupeFileInfo::new(occupant.clone(), "mp4".to_string()),
        ];
        let identities = capture_reviewed_identities(&[DuplicateGroup::new("movie".to_string(), files.to_vec())]);
        let sorted_files: Vec<&DupeFileInfo> = files.iter().collect();
        let kept_locked_during_delete = Cell::new(false);
        let occupant_locked_during_delete = Cell::new(false);
        let delete_fn = |path: &Path| -> std::io::Result<()> {
            kept_locked_during_delete.set(observer_store.is_locked_by_other(&kept).unwrap().is_some());
            occupant_locked_during_delete.set(observer_store.is_locked_by_other(&occupant).unwrap().is_some());
            std::fs::remove_file(path)
        };
        let mut changes = Vec::new();

        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &identities,
            &delete_fn,
            Some(&dupefind_store),
            None,
            &mut changes,
        )
        .expect("keep with rename onto occupant should succeed");

        assert!(
            kept_locked_during_delete.get() && occupant_locked_during_delete.get(),
            "both source and occupant must be locked during rename-onto-occupant"
        );
        assert!(!kept.exists());
        assert_eq!(std::fs::read(&occupant).unwrap(), b"A");
        assert!(observer_store.is_locked_by_other(&occupant).unwrap().is_none());
    }
}

#[cfg(test)]
mod test_identity_guarded_disposal {
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};

    use cli_tools_common::test_support::TempTree;

    use super::*;

    fn keep_first_action() -> Vec<GroupAction> {
        vec![GroupAction {
            group_index: 0,
            action: DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
        }]
    }

    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_directory() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        std::fs::remove_file(&victim).unwrap();
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("important.txt"), "keep").unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();

        apply_actions_with_identities(&[group], &keep_first_action(), &identities, &disposer, &mut changes).unwrap();

        assert!(!disposer_called.get(), "disposer must not be called for a directory");
        assert_eq!(changes, Vec::<PathChange>::new(), "no removal may be queued");
        assert_eq!(std::fs::read_to_string(victim.join("important.txt")).unwrap(), "keep");
    }

    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_same_size_same_mtime_file_or_modified() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "123456");
        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&victim)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        let replacement = tree.file_with("replacement.mp4", "654321");
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        std::fs::remove_file(&victim).unwrap();
        std::fs::rename(&replacement, &victim).unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "654321");

        // Re-capture identity, then modify the file in place (same inode, new size).
        let updated_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        std::fs::write(&victim, "longer in-place update").unwrap();
        apply_actions_with_identities(
            &[group],
            &keep_first_action(),
            &updated_identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "longer in-place update");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_delete_when_duplicate_is_replaced_by_symlink_or_missing_identity() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let target = tree.file_with("other.mp4", "target");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));

        std::fs::remove_file(&victim).unwrap();
        std::os::unix::fs::symlink(&target, &victim).unwrap();

        let disposer_called = Cell::new(false);
        let disposer = |_: &Path| -> std::io::Result<()> {
            disposer_called.set(true);
            Ok(())
        };
        let mut changes = Vec::new();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &identities,
            &disposer,
            &mut changes,
        )
        .unwrap();

        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert!(std::fs::symlink_metadata(&victim).unwrap().file_type().is_symlink());

        // Missing victim identity must fail closed even when the keeper is verified and victim is a regular file.
        std::fs::remove_file(&victim).unwrap();
        std::fs::write(&victim, "fresh regular").unwrap();
        let keeper_only: HashMap<PathBuf, RegularFileIdentity> = identities
            .iter()
            .filter(|(path, _)| *path != &victim)
            .map(|(path, identity)| (path.clone(), *identity))
            .collect();
        apply_actions_with_identities(
            std::slice::from_ref(&group),
            &keep_first_action(),
            &keeper_only,
            &disposer,
            &mut changes,
        )
        .unwrap();
        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "fresh regular");

        // Missing keeper identity must also fail closed and return an error without touching victim.
        assert!(
            apply_actions_with_identities(&[group], &keep_first_action(), &HashMap::new(), &disposer, &mut changes)
                .is_err()
        );
        assert!(!disposer_called.get());
        assert_eq!(changes, Vec::<PathChange>::new());
        assert_eq!(tree.read("b.mp4"), "fresh regular");
    }

    #[test]
    fn deletes_unchanged_reviewed_regular_file_and_records_removal() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let mut changes = Vec::new();

        apply_actions_with_identities(
            &[group],
            &keep_first_action(),
            &identities,
            &|staged| std::fs::remove_file(staged),
            &mut changes,
        )
        .unwrap();

        assert!(!victim.exists());
        assert_eq!(changes, vec![PathChange::removed_file(&victim)]);
    }

    #[test]
    fn interactive_lock_fails_closed_on_store_errors_and_skips_deletion() {
        let tree = TempTree::new();
        let kept = tree.file_with("a.mp4", "keeper");
        let victim = tree.file_with("b.mp4", "victim");
        let db_path = tree.join("locks.redb");
        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(kept, "mp4".to_string()),
                DupeFileInfo::new(victim.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        assert!(matches!(
            acquire_lock(None, std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Proceed(None)
        ));

        let store = ActiveLockStore::open_at(db_path.clone(), "dupefind").unwrap();
        assert!(matches!(
            acquire_lock(Some(&store), std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Proceed(Some(_))
        ));

        let other = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let busy = other.try_acquire(std::slice::from_ref(&victim), "convert").unwrap();
        assert!(matches!(
            acquire_lock(Some(&store), std::slice::from_ref(&victim), "delete", &victim),
            LockAttempt::Locked
        ));
        drop(busy);

        let failing = ActiveLockStore::open_at(db_path, "dupefind")
            .unwrap()
            .with_injected_acquire_failure("simulated redb write failure");
        let mut changes = Vec::new();
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&failing),
            None,
            &mut changes,
        )
        .unwrap();

        assert!(victim.is_file(), "victim must survive when lock acquisition fails");
        assert!(
            changes.is_empty(),
            "no path change may be recorded when lock acquisition fails"
        );
    }

    #[test]
    fn keep_skips_when_keeper_is_locked_and_aborts_when_keeper_changes_or_vanishes() {
        let tree = TempTree::new();
        let keeper = tree.file_with("a.mp4", "old keeper");
        let backup = tree.file_with("b.mp4", "backup copy");
        let extra = tree.file_with("c.mp4", "third copy");
        let db_path = tree.join("locks.redb");

        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(keeper.clone(), "mp4".to_string()),
                DupeFileInfo::new(backup.clone(), "mp4".to_string()),
                DupeFileInfo::new(extra.clone(), "mp4".to_string()),
            ],
        );
        let identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();

        // Held keeper lease by another tool skips the entire group without deleting backups.
        let other_tool = ActiveLockStore::open_at(db_path.clone(), "vconvert").unwrap();
        let keeper_lease = other_tool
            .try_acquire(std::slice::from_ref(&keeper), "convert")
            .unwrap();
        let dupe_store = ActiveLockStore::open_at(db_path, "dupefind").unwrap();
        let mut changes = Vec::new();
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .unwrap();
        assert!(backup.is_file(), "held keeper lease must protect backup copies");
        assert!(extra.is_file(), "held keeper lease must protect extra copies");
        assert_eq!(changes, Vec::<PathChange>::new());
        drop(keeper_lease);

        // Replacing the keeper with a same-size, same-mtime regular file must abort before deleting backups.
        let original_mtime = std::fs::metadata(&keeper).unwrap().modified().unwrap();
        let temp_replacement = tree.file_with("a.mp4.new", "new keeper");
        std::fs::File::options()
            .write(true)
            .open(&temp_replacement)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        std::fs::rename(&temp_replacement, &keeper).unwrap();

        let replaced_err = apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: None,
            },
            &identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .expect_err("replaced keeper must fail closed");
        assert!(
            replaced_err.to_string().contains("changed since review"),
            "{replaced_err:#}"
        );
        assert!(backup.is_file(), "backup must survive when keeper was replaced");
        assert!(extra.is_file(), "extra copy must survive when keeper was replaced");
        assert_eq!(changes, Vec::<PathChange>::new());

        // Missing keeper must abort without touching backups.
        std::fs::remove_file(&keeper).unwrap();
        assert!(
            apply_single_group_action(
                &sorted_files,
                &DuplicateAction::Keep {
                    keep_index: 0,
                    new_name: None,
                },
                &identities,
                &|staged| std::fs::remove_file(staged),
                Some(&dupe_store),
                None,
                &mut changes,
            )
            .is_err()
        );
        assert!(backup.is_file());
        assert!(extra.is_file());
    }

    #[test]
    fn keep_with_rename_rejects_replaced_keeper_and_succeeds_for_unchanged_keeper() {
        let tree = TempTree::new();
        let keeper = tree.file_with("a.mp4", "old keeper");
        let backup = tree.file_with("b.mp4", "backup copy");
        let extra = tree.file_with("c.mp4", "third copy");
        let db_path = tree.join("locks.redb");

        let group = DuplicateGroup::new(
            "movie".to_string(),
            vec![
                DupeFileInfo::new(keeper.clone(), "mp4".to_string()),
                DupeFileInfo::new(backup, "mp4".to_string()),
                DupeFileInfo::new(extra.clone(), "mp4".to_string()),
            ],
        );
        let stale_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        let sorted_files: Vec<&DupeFileInfo> = group.files.iter().sorted_by_key(|file| &file.path).collect();
        let dupe_store = ActiveLockStore::open_at(db_path, "dupefind").unwrap();
        let mut changes = Vec::new();

        let temp_replacement = tree.file_with("a.mp4.new", "fresh keeper");
        std::fs::rename(&temp_replacement, &keeper).unwrap();

        let rename_err = apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &stale_identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .expect_err("keep-with-rename must fail closed when keeper was replaced");
        assert!(
            rename_err.to_string().contains("changed since review"),
            "{rename_err:#}"
        );
        assert_eq!(tree.read("b.mp4"), "backup copy");
        assert!(extra.is_file());
        assert_eq!(changes, Vec::<PathChange>::new());

        // Normal success case with an active lock store and rename onto occupant's name.
        let fresh_identities = capture_reviewed_identities(std::slice::from_ref(&group));
        apply_single_group_action(
            &sorted_files,
            &DuplicateAction::Keep {
                keep_index: 0,
                new_name: Some("b".to_string()),
            },
            &fresh_identities,
            &|staged| std::fs::remove_file(staged),
            Some(&dupe_store),
            None,
            &mut changes,
        )
        .unwrap();
        assert!(!keeper.exists());
        assert_eq!(tree.read("b.mp4"), "fresh keeper");
        assert!(!extra.exists());
        assert_eq!(changes.len(), 3);
    }
}

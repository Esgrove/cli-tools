//! Safe file handling shared by the tools that rename, move, and copy files.
//!
//! Provides same file detection, case only rename detection,
//! a collision aware rename that never replaces a different file unless asked to,
//! destination reservations for detecting collisions within one batch,
//! atomic file writes, and a recursive directory copy that refuses to copy a directory into itself.
//! [`copy_file_with_progress`] copies one file through a staged sibling,
//! and [`stage_file_copy`] leaves the publishing to the caller, so it can verify the copy first.
//! Cross device moves can report their copy progress through [`CopyProgress`].
//! Completed moves and removals can be recorded as [`PathChange`] values for updating file indexes,
//! and [`file_reference`] reads the NTFS file reference those indexes store.

use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
#[cfg(test)]
use std::path::PathBuf;
use std::path::{Component, Path};

#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

use crate::into_nfc;
use crate::paths::trash_or_delete_file;
#[cfg(windows)]
use crate::utils::null_terminated_path;

mod copy;
mod directory_metadata;
mod identity;
mod path_change;
#[cfg(feature = "transfer")]
mod pipelined_copy;
mod progress_copy;
mod staged_copy;
mod staged_file;
#[cfg(windows)]
mod windows_metadata;

#[cfg(all(test, unix))]
use copy::resolve_symlink_target;
#[cfg(test)]
use copy::{copy_dir_contents_exclusive, copy_file_with_times_reporting, replace_target_with_staged_copy};
use copy::{copy_symlink, create_unique_sibling_file};
use identity::same_entry_metadata_without_following;
#[cfg(test)]
use identity::{
    has_valid_windows_file_id, paths_refer_to_same_file_by_canonical_path, same_windows_file_id, windows_file_reference,
};

pub use copy::{
    copy_dir_recursive, copy_dir_recursive_exclusive, copy_file_with_times, create_unique_sibling_directory,
    stage_dir_copy, unique_sibling_path, write_atomically,
};
pub use directory_metadata::{copy_directory_metadata, set_directory_times};
pub use identity::{
    RegularFileIdentity, directory_is_case_sensitive, file_reference, is_case_only_change, paths_refer_to_same_entry,
    paths_refer_to_same_file,
};
pub use path_change::PathChange;
#[cfg(feature = "transfer")]
pub use pipelined_copy::{ChunkObserver, PipelineOptions, read_file_unbuffered, stage_file_copy_pipelined};
pub use progress_copy::CopyProgress;
pub use staged_copy::{
    CopyOptions, CopyOutcome, STAGED_COPY_EXTENSION, StagedCopy, copy_file_with_progress, remove_copied_source,
    stage_file_copy, stage_file_copy_observed,
};
pub use staged_file::StagedFile;

/// Extension of the hidden sibling directory that holds a file while it is disposed of.
pub const DISPOSAL_DIRECTORY_EXTENSION: &str = "dispose-tmp";

/// Planned destination paths for one batch of renames or moves.
///
/// Paths are compared case-insensitively and normalized to Unicode NFC.
/// Names that differ only by case or canonical Unicode spelling count as collisions on every file system.
#[derive(Debug, Default, Clone)]
pub struct TargetReservations {
    reserved: HashSet<String>,
}

/// Callback invoked after a cross-device copy completes to verify `copied` matches `source`.
pub type CopyVerifier<'a> = &'a dyn Fn(&Path, &Path) -> io::Result<()>;

/// What to do when a rename target already exists and is a different file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwritePolicy {
    /// Leave both files in place and report the rename as skipped.
    Skip,
    /// Replace the existing target file. Existing directories are never replaced.
    Overwrite,
    /// Return an `AlreadyExists` error.
    Error,
}

/// Result of a [`safe_rename`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameOutcome {
    /// Source and target are the same entry with the same name, so nothing was done.
    Unchanged,
    /// The source was renamed to the target.
    Renamed,
    /// The source was renamed to a different spelling of its own name through a temporary name,
    /// for example a capitalization only change on a case-insensitive file system.
    CaseRenamed,
    /// The target is a different existing file and the policy was [`OverwritePolicy::Skip`].
    SkippedExisting,
}

/// Result of a [`safe_move_file`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveResult {
    /// Source and destination were the same entry with the same name.
    Unchanged,
    /// Source was moved via same-filesystem rename.
    Renamed,
    /// Source was copied across devices, verified, atomically published, and removed.
    CopiedAndRemoved,
    /// Destination already existed and the policy was [`OverwritePolicy::Skip`].
    SkippedExisting,
}

impl TargetReservations {
    /// Create an empty set of reservations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserve a destination path.
    ///
    /// Returns `false` when the path or an equivalent spelling is already reserved.
    pub fn reserve(&mut self, path: &Path) -> bool {
        self.reserved.insert(Self::key(path))
    }

    /// Check whether a path or an equivalent spelling is already reserved.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        self.reserved.contains(&Self::key(path))
    }

    /// Comparison key for a path, normalized before applying lowercase mappings.
    fn key(path: &Path) -> String {
        into_nfc(path.to_string_lossy().into_owned()).to_lowercase()
    }
}

/// Rename `source` to `target` without silently replacing a different file.
///
/// - Identical paths return [`RenameOutcome::Unchanged`] after verifying the source exists.
/// - When the target already exists and is the source itself under a different spelling,
///   such as a capitalization only change on a case-insensitive file system,
///   the rename goes through a temporary sibling name so the new spelling is applied.
/// - When the target is a different existing entry, the `policy` decides.
///   An existing directory is never replaced.
///
/// On Windows a file that appears at the target after that check is not replaced either,
/// unless the policy is [`OverwritePolicy::Overwrite`].
/// Other platforms check and rename with separate system calls, so such a file can be replaced there.
///
/// # Errors
/// Returns an error if `source` does not exist or a rename fails,
/// or if the target is a different existing entry and the policy is [`OverwritePolicy::Error`],
/// or the policy is [`OverwritePolicy::Overwrite`] and the target is a directory.
pub fn safe_rename(source: &Path, target: &Path, policy: OverwritePolicy) -> io::Result<RenameOutcome> {
    let source_metadata = fs::symlink_metadata(source)?;

    if source == target {
        return Ok(RenameOutcome::Unchanged);
    }

    if let Ok(target_metadata) = fs::symlink_metadata(target) {
        if paths_refer_to_same_entry(source, target) {
            if source.file_name() == target.file_name() {
                return Ok(RenameOutcome::Unchanged);
            }
            rename_through_temporary(source, target)?;
            return Ok(RenameOutcome::CaseRenamed);
        }

        match policy {
            OverwritePolicy::Skip => return Ok(RenameOutcome::SkippedExisting),
            OverwritePolicy::Error => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Target already exists: {}", target.display()),
                ));
            }
            OverwritePolicy::Overwrite => {
                if target_metadata.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        format!("Refusing to replace existing directory: {}", target.display()),
                    ));
                }
                // On POSIX, `rename` between two distinct hard links to the same inode is a no-op
                // and leaves the source entry behind. Removing the source completes the move
                // while keeping the inode alive through the target entry.
                if same_entry_metadata_without_following(source, target).is_some_and(|(is_directory, _)| !is_directory)
                {
                    remove_file_or_symlink(source)?;
                    return Ok(RenameOutcome::Renamed);
                }
                if needs_staged_backup_before_overwrite(&source_metadata, &target_metadata) {
                    rename_over_staged_target(source, target)?;
                } else {
                    rename_over_existing_file(source, target, &target_metadata)?;
                }
                return Ok(RenameOutcome::Renamed);
            }
        }
    }

    if policy == OverwritePolicy::Overwrite {
        fs::rename(source, target)?;
        return Ok(RenameOutcome::Renamed);
    }
    match rename_without_replacing(source, target) {
        Ok(()) => Ok(RenameOutcome::Renamed),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && policy == OverwritePolicy::Skip => {
            Ok(RenameOutcome::SkippedExisting)
        }
        Err(error) => Err(error),
    }
}

/// Move a file to `destination`, falling back to verified copy-and-remove only on `CrossesDevices`.
///
/// Non-cross-device errors such as `PermissionDenied`, `NotFound`, or `AlreadyExists` fail fast
/// instead of triggering an unnecessary multi-gigabyte copy.
/// When a cross-device copy is required, contents are staged to an `O_EXCL` sibling file,
/// validated with `verify_copy` when provided, published respecting `policy`, and only then is `source` removed.
///
/// # Errors
/// Returns an error if moving, copying, verifying, or removing the source file fails.
pub fn safe_move_file(
    source: &Path,
    destination: &Path,
    policy: OverwritePolicy,
    verify_copy: Option<CopyVerifier<'_>>,
) -> io::Result<MoveResult> {
    safe_move_file_with_progress(source, destination, policy, verify_copy, None)
}

/// Move a file like [`safe_move_file`], reporting the bytes of a cross device copy to `progress`.
///
/// A same device rename reports nothing, since no bytes are copied.
/// When `progress` returns false the copy stops, the partial copy is removed,
/// the source is kept, and the move fails with `ErrorKind::Interrupted`.
///
/// # Errors
/// Returns an error if moving, copying, verifying, or removing the source file fails, or the copy was stopped.
pub fn safe_move_file_with_progress(
    source: &Path,
    destination: &Path,
    policy: OverwritePolicy,
    verify_copy: Option<CopyVerifier<'_>>,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<MoveResult> {
    match safe_rename(source, destination, policy) {
        Ok(RenameOutcome::Unchanged) => Ok(MoveResult::Unchanged),
        Ok(RenameOutcome::SkippedExisting) => Ok(MoveResult::SkippedExisting),
        Ok(RenameOutcome::Renamed | RenameOutcome::CaseRenamed) => Ok(MoveResult::Renamed),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            move_file_by_copy(source, destination, policy, verify_copy, progress)
        }
        Err(error) => Err(error),
    }
}

/// Move a file by copying it, for when a rename cannot move it.
///
/// Copies `source` to a temporary sibling of `destination`, verifies the copy with `verify_copy` when provided,
/// publishes it respecting `policy`, and only then removes `source`.
/// The copied bytes are reported to `progress` when provided.
/// A failed or stopped copy removes the temporary file and keeps the source.
/// The copy keeps the metadata that [`copy_file_with_progress`] keeps.
///
/// # Errors
/// Returns an error if copying, verifying, publishing, or removing the source file fails, or the copy was stopped.
pub fn move_file_by_copy(
    source: &Path,
    destination: &Path,
    policy: OverwritePolicy,
    verify_copy: Option<CopyVerifier<'_>>,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<MoveResult> {
    let source_meta = fs::symlink_metadata(source)?;

    if source == destination {
        return Ok(MoveResult::Unchanged);
    }

    if let Ok(target_meta) = fs::symlink_metadata(destination) {
        if paths_refer_to_same_entry(source, destination) {
            if source.file_name() == destination.file_name() {
                return Ok(MoveResult::Unchanged);
            }
            rename_through_temporary(source, destination)?;
            return Ok(MoveResult::Renamed);
        }

        match policy {
            OverwritePolicy::Skip => return Ok(MoveResult::SkippedExisting),
            OverwritePolicy::Error => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Target already exists: {}", destination.display()),
                ));
            }
            OverwritePolicy::Overwrite => {
                if target_meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        format!("Refusing to replace existing directory: {}", destination.display()),
                    ));
                }
            }
        }
    }

    if source_meta.file_type().is_symlink() {
        let (temp_file, temp_path) = create_unique_sibling_file(destination, "move-tmp", None)?;
        drop(temp_file);
        let _ = fs::remove_file(&temp_path);
        let mut visited = HashSet::new();
        let publish_result = (|| -> io::Result<MoveResult> {
            copy_symlink(source, &temp_path, &mut visited)?;
            publish_copy(&temp_path, source, destination, policy)
        })();
        if publish_result.is_err() {
            remove_staging_path(&temp_path);
        }
        return publish_result;
    }

    let staged = stage_file_copy(source, destination, CopyOptions::new(policy).with_move(true), progress)?;
    if let Some(verify) = verify_copy {
        verify(source, staged.path())?;
    }
    let source_identity = staged.source_identity();
    match staged.publish(policy)? {
        CopyOutcome::SkippedExisting => Ok(MoveResult::SkippedExisting),
        CopyOutcome::Copied(_) => {
            remove_copied_source(source, source_identity)?;
            Ok(MoveResult::CopiedAndRemoved)
        }
    }
}

/// Recursively remove empty subdirectories beneath `root` without following symlinks or deleting `root`.
///
/// Returns the number of removed empty directories.
///
/// # Errors
/// Returns an error if a directory
/// that appeared empty cannot be removed for a reason other than becoming non-empty concurrently.
pub fn remove_empty_directories(root: &Path) -> io::Result<usize> {
    let mut removed = 0usize;
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .contents_first(true)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        if crate::is_directory_empty(entry.path()) {
            match fs::remove_dir(entry.path()) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(removed)
}

/// Check that the existing parent directories of `target` beneath `root` are real directories.
///
/// The caller supplies a trusted `root`, which is not checked.
/// Missing directories are allowed, and the target entry itself is not inspected.
/// This check does not protect against concurrent changes to the path.
///
/// # Errors
/// Returns an error if `target` is not a descendant of `root`, contains non-normal components below it,
/// has a symlink or other non-directory parent beneath it, or a parent cannot be inspected.
pub fn check_destination_parents(root: &Path, target: &Path) -> io::Result<()> {
    let invalid_target = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Destination {} is not a normal path below {}",
                target.display(),
                root.display()
            ),
        )
    };
    let mut components = target.strip_prefix(root).map_err(|_| invalid_target())?.components();
    if !matches!(components.next_back(), Some(Component::Normal(_))) {
        return Err(invalid_target());
    }

    let mut directory = root.to_path_buf();
    for component in components {
        let Component::Normal(name) = component else {
            return Err(invalid_target());
        };
        directory.push(name);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("Destination parent is not a real directory: {}", directory.display()),
                ));
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// Dispose of a regular file only if it still matches `expected`, using [`trash_or_delete_file`].
///
/// The entry is moved into an exclusively created sibling staging directory,
/// re-verified against `expected`, and only then passed to file-only disposal.
/// If the entry changed before staging, it is restored without overwriting any replacement at `path`.
/// A trashed file is trashed from the staging directory,
/// so the trash records that directory as its original location and restores the file into it, next to `path`.
///
/// # Errors
/// Returns `InvalidInput` if `path` is not a regular file or no longer matches `expected`,
/// or any I/O error from staging, verification, disposal, or rollback.
pub fn dispose_verified_regular_file(path: &Path, expected: RegularFileIdentity) -> io::Result<()> {
    dispose_verified_regular_file_with(path, expected, trash_or_delete_file)
}

/// Dispose of a regular file only if it still matches `expected`, using a caller-supplied disposer.
///
/// Isolates the candidate in an exclusively claimed sibling directory before invoking `dispose_fn`
/// so a concurrent replacement at `path` can never be handed to a path-based disposer.
/// On mismatch or disposal error, restores the staged entry without clobbering any new entry at `path`.
///
/// # Errors
/// Returns `InvalidInput` if `path` is not a regular file or no longer matches `expected`,
/// or any I/O error from staging, verification, disposal, or rollback.
pub fn dispose_verified_regular_file_with(
    path: &Path,
    expected: RegularFileIdentity,
    dispose_fn: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    dispose_verified_regular_file_with_hooks(path, expected, || {}, dispose_fn)
}

/// Remove a temporary staging file, symlink, or directory on rollback or skip.
pub(super) fn remove_staging_path(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let mut permissions = metadata.permissions();
            if !metadata.file_type().is_symlink() && permissions.readonly() {
                #[expect(
                    clippy::permissions_set_readonly_false,
                    reason = "clearing the read-only flag is intended here"
                )]
                permissions.set_readonly(false);
                let _ = fs::set_permissions(path, permissions);
            }
            let _ = remove_file_or_symlink(path);
        }
    }
}

/// Publish the finished copy of a link at `destination` respecting `policy`, and remove `source` once it is published.
///
/// When a destination appeared since the copy started and `policy` skips it,
/// the copy is discarded and the source is kept.
fn publish_copy(
    temp_path: &Path,
    source: &Path,
    destination: &Path,
    policy: OverwritePolicy,
) -> io::Result<MoveResult> {
    match safe_rename(temp_path, destination, policy)? {
        RenameOutcome::SkippedExisting => {
            remove_staging_path(temp_path);
            Ok(MoveResult::SkippedExisting)
        }
        RenameOutcome::Renamed | RenameOutcome::CaseRenamed | RenameOutcome::Unchanged => {
            remove_file_or_symlink(source)?;
            Ok(MoveResult::CopiedAndRemoved)
        }
    }
}

/// Rename `source` to `target`, and fail with `AlreadyExists` when something is there.
#[cfg(windows)]
fn rename_without_replacing(source: &Path, target: &Path) -> io::Result<()> {
    let (source, target) = (null_terminated_path(source), null_terminated_path(target));
    // Without flags the call neither replaces a file nor copies to another volume.
    #[expect(unsafe_code, reason = "the standard library always replaces the target")]
    // SAFETY: Both strings end with a zero and live through the call.
    let is_renamed = unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0) };
    if is_renamed == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Rename `source` to `target`, which the caller has checked to be free.
#[cfg(not(windows))]
fn rename_without_replacing(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)
}

/// Return whether an existing non-directory `target` must be staged aside before `fs::rename(source, target)`.
fn needs_staged_backup_before_overwrite(source_metadata: &fs::Metadata, target_metadata: &fs::Metadata) -> bool {
    if source_metadata.is_dir() {
        return true;
    }
    #[cfg(windows)]
    if source_metadata.file_type().is_symlink_dir() || target_metadata.file_type().is_symlink_dir() {
        return true;
    }
    #[cfg(not(windows))]
    let _ = target_metadata;
    false
}

/// Rename `source` over an existing non-directory `target` without unlinking `target` up front.
///
/// On Windows, a read-only regular file target has its read-only flag cleared right before the rename
/// and restored if the rename fails, so the original file and its attributes survive any error.
fn rename_over_existing_file(source: &Path, target: &Path, target_metadata: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    let restored_permissions = if !target_metadata.file_type().is_symlink() && target_metadata.permissions().readonly()
    {
        let original = target_metadata.permissions();
        let mut writable = original.clone();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "clearing the read-only flag is intended here"
        )]
        writable.set_readonly(false);
        fs::set_permissions(target, writable)?;
        Some(original)
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = target_metadata;

    match fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            #[cfg(windows)]
            if let Some(original) = restored_permissions {
                let _ = fs::set_permissions(target, original);
            }
            Err(error)
        }
    }
}

/// Move `target` into a unique hidden sibling backup directory, rename `source` into place,
/// and discard the backup only after the rename succeeds.
///
/// When the rename fails, `target` is restored and the original error is returned unchanged.
/// If restoration fails or another entry already occupies `target`, the backup is kept and named in the error.
fn rename_over_staged_target(source: &Path, target: &Path) -> io::Result<()> {
    rename_over_staged_target_with(source, target, |from, to| fs::rename(from, to))
}

/// Implementation of [`rename_over_staged_target`] taking the replacement step for tests.
fn rename_over_staged_target_with(
    source: &Path,
    target: &Path,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let file_name = target.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Target has no file name: {}", target.display()),
        )
    })?;
    let backup_directory = create_unique_sibling_directory(target, "overwrite-backup")?;
    let backup_path = backup_directory.join(file_name);
    if let Err(error) = fs::rename(target, &backup_path) {
        let _ = fs::remove_dir(&backup_directory);
        return Err(error);
    }

    match rename(source, target) {
        Ok(()) => {
            remove_staging_path(&backup_path);
            let _ = fs::remove_dir(&backup_directory);
            Ok(())
        }
        Err(rename_error) => {
            if fs::symlink_metadata(target).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{rename_error}. Could not restore {} because another entry appeared. Original target is preserved at {}",
                        target.display(),
                        backup_path.display()
                    ),
                ));
            }
            if let Err(restore_error) = fs::rename(&backup_path, target) {
                return Err(io::Error::other(format!(
                    "{rename_error}. Could not restore {}: {restore_error}. Original target is preserved at {}",
                    target.display(),
                    backup_path.display()
                )));
            }
            let _ = fs::remove_dir(&backup_directory);
            Err(rename_error)
        }
    }
}

/// Remove a regular file or symbolic link without following it.
///
/// Windows represents directory symlinks as directory reparse points that must be unlinked with `remove_dir`
/// rather than `remove_file`.
fn remove_file_or_symlink(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if fs::symlink_metadata(path)?.file_type().is_symlink_dir() {
        return fs::remove_dir(path);
    }
    fs::remove_file(path)
}

/// Isolate `path` into a private sibling directory, re-verify `expected`, and dispose or roll back safely.
fn dispose_verified_regular_file_with_hooks(
    path: &Path,
    expected: RegularFileIdentity,
    before_stage_rename: impl FnOnce(),
    dispose_fn: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let current = RegularFileIdentity::capture(path)?;
    if current != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Refusing to dispose changed file: {}", path.display()),
        ));
    }

    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Path has no file name: {}", path.display()),
        )
    })?;
    let staging_dir = create_unique_sibling_directory(path, DISPOSAL_DIRECTORY_EXTENSION)?;
    let staged_path = staging_dir.join(file_name);

    before_stage_rename();
    if let Err(error) = fs::rename(path, &staged_path) {
        let _ = fs::remove_dir(&staging_dir);
        return Err(error);
    }

    if RegularFileIdentity::capture(&staged_path).ok() != Some(expected) {
        return Err(rollback_staged_disposal(
            &staged_path,
            path,
            &staging_dir,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Refusing to dispose file that changed before staging: {}",
                    path.display()
                ),
            ),
        ));
    }

    if let Err(error) = dispose_fn(&staged_path) {
        if fs::symlink_metadata(&staged_path).is_ok() {
            return Err(rollback_staged_disposal(&staged_path, path, &staging_dir, error));
        }
        let _ = fs::remove_dir(&staging_dir);
        return Err(error);
    }

    let _ = fs::remove_dir(&staging_dir);
    Ok(())
}

/// Restore `staged_path` back to `original_path` without overwriting a concurrent entry.
///
/// Preserves `staged_path` in `staging_dir` if restoring hits a conflict and reports its location.
fn rollback_staged_disposal(
    staged_path: &Path,
    original_path: &Path,
    staging_dir: &Path,
    original_error: io::Error,
) -> io::Error {
    match safe_rename(staged_path, original_path, OverwritePolicy::Error) {
        Ok(_) => {
            let _ = fs::remove_dir(staging_dir);
            original_error
        }
        Err(restore_error) => io::Error::new(
            original_error.kind(),
            format!(
                "{original_error}; could not restore to {} ({restore_error}), preserved entry at {}",
                original_path.display(),
                staged_path.display()
            ),
        ),
    }
}

/// Rename through a unique temporary sibling of the target, for spelling only changes.
fn rename_through_temporary(source: &Path, target: &Path) -> io::Result<()> {
    let temporary = unique_sibling_path(target, "rename-tmp");
    fs::rename(source, &temporary)?;
    if let Err(error) = fs::rename(&temporary, target) {
        // Put the source back under its original name so nothing is left behind under the temporary name.
        let _ = fs::rename(&temporary, source);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod test_file_handling_bugfixes {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn safe_rename_returns_not_found_when_source_is_missing_and_target_exists() {
        let directory = TempDir::new().unwrap();
        let missing = directory.path().join("missing.txt");
        let existing = directory.path().join("existing.txt");
        fs::write(&existing, "keep").unwrap();

        let err =
            safe_rename(&missing, &existing, OverwritePolicy::Skip).expect_err("missing source should return NotFound");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "keep");
    }

    #[test]
    fn safe_rename_skip_does_not_replace_hard_link_with_case_variant_source_path() {
        let directory = TempDir::new().unwrap();
        if directory_is_case_sensitive(directory.path()).unwrap() {
            return;
        }
        let first = directory.path().join("Photo.JPG");
        let second = directory.path().join("other.jpg");
        fs::write(&first, "shared").unwrap();
        fs::hard_link(&first, &second).unwrap();

        let lowercase_first = directory.path().join("photo.jpg");
        let outcome = safe_rename(&lowercase_first, &second, OverwritePolicy::Skip).unwrap();
        assert_eq!(outcome, RenameOutcome::SkippedExisting);
        assert!(first.exists());
        assert!(second.exists());
    }

    #[test]
    fn directory_is_case_sensitive_ignores_preexisting_uppercase_probe() {
        let directory = TempDir::new().unwrap();
        let expected = directory_is_case_sensitive(directory.path()).unwrap();
        fs::write(directory.path().join(".CASE-PROBE.TMP"), b"").unwrap();

        let actual = directory_is_case_sensitive(directory.path()).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn safe_move_file_moves_and_respects_skip_policy() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        fs::write(&src, "payload").unwrap();

        let outcome = safe_move_file(&src, &dst, OverwritePolicy::Skip, None).unwrap();
        assert_eq!(outcome, MoveResult::Renamed);
        assert!(!src.exists());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "payload");

        let other = dir.path().join("other.txt");
        fs::write(&other, "other").unwrap();
        let skipped = safe_move_file(&other, &dst, OverwritePolicy::Skip, None).unwrap();
        assert_eq!(skipped, MoveResult::SkippedExisting);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "payload");
    }

    #[test]
    fn remove_empty_directories_prunes_nested_empties_only() {
        let dir = TempDir::new().unwrap();
        let empty_nested = dir.path().join("a").join("b");
        let kept = dir.path().join("kept");
        fs::create_dir_all(&empty_nested).unwrap();
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("file.txt"), b"x").unwrap();

        let removed = remove_empty_directories(dir.path()).unwrap();
        assert_eq!(removed, 2);
        assert!(!dir.path().join("a").exists());
        assert!(kept.join("file.txt").exists());
    }
}

#[cfg(test)]
mod test_case_only_change {
    use super::*;

    #[test]
    fn detects_capitalization_change_in_same_directory() {
        assert!(is_case_only_change(
            Path::new("dir/Photo.JPG"),
            Path::new("dir/Photo.jpg")
        ));
        assert!(is_case_only_change(
            Path::new("dir/ärrä.txt"),
            Path::new("dir/ÄRRÄ.txt")
        ));
    }

    #[test]
    fn rejects_identical_names_other_directories_and_different_names() {
        assert!(!is_case_only_change(Path::new("dir/a.txt"), Path::new("dir/a.txt")));
        assert!(!is_case_only_change(Path::new("one/a.txt"), Path::new("two/A.txt")));
        assert!(!is_case_only_change(Path::new("dir/a.txt"), Path::new("dir/b.txt")));
    }
}

#[cfg(test)]
mod test_safe_rename {
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;

    use tempfile::TempDir;

    #[test]
    fn renames_to_free_target() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        let target = directory.path().join("b.txt");
        fs::write(&source, "a").expect("write");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("rename");

        assert_eq!(outcome, RenameOutcome::Renamed);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).expect("read"), "a");
    }

    #[test]
    fn identical_paths_are_unchanged() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        fs::write(&source, "a").expect("write");

        let outcome = safe_rename(&source, &source, OverwritePolicy::Overwrite).expect("rename");

        assert_eq!(outcome, RenameOutcome::Unchanged);
        assert_eq!(fs::read_to_string(&source).expect("read"), "a");
    }

    #[test]
    fn case_only_rename_applies_new_spelling() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("Photo.JPG");
        let target = directory.path().join("Photo.jpg");
        fs::write(&source, "photo").expect("write");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("rename");

        assert!(matches!(outcome, RenameOutcome::Renamed | RenameOutcome::CaseRenamed));
        let names: Vec<String> = fs::read_dir(directory.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Photo.jpg".to_string()]);
        assert_eq!(fs::read_to_string(&target).expect("read"), "photo");
    }

    #[test]
    fn different_file_differing_by_case_is_not_replaced() {
        let directory = TempDir::new().expect("temp directory");
        if !directory_is_case_sensitive(directory.path()).expect("probe") {
            return;
        }
        let source = directory.path().join("Photo.JPG");
        let target = directory.path().join("Photo.jpg");
        fs::write(&source, "upper").expect("write");
        fs::write(&target, "original").expect("write");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("rename");

        assert_eq!(outcome, RenameOutcome::SkippedExisting);
        assert_eq!(fs::read_to_string(&source).expect("read"), "upper");
        assert_eq!(fs::read_to_string(&target).expect("read"), "original");
    }

    #[test]
    fn skip_policy_keeps_both_files() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        let target = directory.path().join("b.txt");
        fs::write(&source, "a").expect("write");
        fs::write(&target, "b").expect("write");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("rename");

        assert_eq!(outcome, RenameOutcome::SkippedExisting);
        assert_eq!(fs::read_to_string(&source).expect("read"), "a");
        assert_eq!(fs::read_to_string(&target).expect("read"), "b");
    }

    #[test]
    fn error_policy_returns_already_exists() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        let target = directory.path().join("b.txt");
        fs::write(&source, "a").expect("write");
        fs::write(&target, "b").expect("write");

        let error = safe_rename(&source, &target, OverwritePolicy::Error).expect_err("should fail");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).expect("read"), "b");
    }

    #[test]
    fn overwrite_policy_replaces_different_file() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        let target = directory.path().join("b.txt");
        fs::write(&source, "a").expect("write");
        fs::write(&target, "b").expect("write");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Overwrite).expect("rename");

        assert_eq!(outcome, RenameOutcome::Renamed);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).expect("read"), "a");
    }

    #[test]
    fn overwrite_policy_never_replaces_directory() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a");
        let target = directory.path().join("b");
        fs::create_dir(&source).expect("create");
        fs::create_dir(&target).expect("create");
        fs::write(target.join("keep.txt"), "keep").expect("write");

        let error = safe_rename(&source, &target, OverwritePolicy::Overwrite).expect_err("should fail");

        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        assert_eq!(fs::read_to_string(target.join("keep.txt")).expect("read"), "keep");
    }

    #[test]
    fn overwrite_directory_preserves_target_when_rename_fails() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        fs::create_dir(&source).expect("create");
        let payload = source.join("payload.txt");
        let target = source.join("target.txt");
        fs::write(&payload, "source payload").expect("write payload");
        fs::write(&target, "existing target").expect("write target");

        let error = safe_rename(&source, &target, OverwritePolicy::Overwrite)
            .expect_err("renaming a directory onto a file inside itself should fail");

        assert!(error.kind() != io::ErrorKind::NotFound, "unexpected error: {error}");
        assert_eq!(fs::read_to_string(&payload).expect("read payload"), "source payload");
        assert_eq!(
            fs::read_to_string(&target).expect("target should survive failed overwrite"),
            "existing target"
        );
    }

    #[test]
    fn overwrite_directory_over_existing_file_succeeds_and_cleans_backup() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        fs::create_dir(&source).expect("create");
        fs::write(source.join("payload.txt"), "new dir payload").expect("write payload");
        let target = directory.path().join("target");
        fs::write(&target, "old file").expect("write target");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Overwrite).expect("overwrite file with dir");

        assert_eq!(outcome, RenameOutcome::Renamed);
        assert!(!source.exists());
        assert!(target.is_dir());
        assert_eq!(
            fs::read_to_string(target.join("payload.txt")).expect("read payload"),
            "new dir payload"
        );
        let remaining_entries: Vec<String> = fs::read_dir(directory.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining_entries, vec!["target".to_string()]);
    }

    #[test]
    fn staged_overwrite_preserves_cross_device_error_after_rollback() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        let target = directory.path().join("target.txt");
        fs::create_dir(&source).expect("create");
        fs::write(&target, "existing").expect("write target");

        let error = rename_over_staged_target_with(&source, &target, |_, _| {
            Err(io::Error::new(io::ErrorKind::CrossesDevices, "different volume"))
        })
        .expect_err("simulated cross-device rename should fail");

        assert_eq!(error.kind(), io::ErrorKind::CrossesDevices);
        assert_eq!(fs::read_to_string(&target).expect("restored target"), "existing");
        let entries: Vec<String> = fs::read_dir(directory.path())
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "backup directory should be removed after rollback: {entries:?}"
        );
    }

    #[test]
    fn staged_overwrite_keeps_backup_when_concurrent_entry_blocks_rollback() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        let target = directory.path().join("target.txt");
        fs::create_dir(&source).expect("create");
        fs::write(&target, "original target").expect("write target");

        let error = rename_over_staged_target_with(&source, &target, |_, destination| {
            fs::write(destination, "concurrent arrival").expect("simulate arrival");
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        })
        .expect_err("failed rename with concurrent arrival should error");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(&target).expect("concurrent arrival"),
            "concurrent arrival"
        );
        let backup = directory.path().join(".target.txt.overwrite-backup").join("target.txt");
        assert!(
            error.to_string().contains(&*backup.to_string_lossy()),
            "error should report preserved backup path: {error}"
        );
        assert_eq!(
            fs::read_to_string(&backup).expect("preserved backup"),
            "original target"
        );
    }

    #[cfg(windows)]
    #[test]
    fn overwrite_readonly_target_preserves_target_and_flag_when_source_cannot_rename() {
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;

        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source.txt");
        let target = directory.path().join("target.txt");
        fs::write(&source, "new contents").expect("write source");
        fs::write(&target, "existing contents").expect("write target");

        let mut permissions = fs::metadata(&target).expect("metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).expect("set readonly");

        // Holding source open without FILE_SHARE_DELETE forces rename to fail on Windows.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&source)
            .expect("lock source");

        let error =
            safe_rename(&source, &target, OverwritePolicy::Overwrite).expect_err("locked source should fail to rename");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(&source).expect("read source"), "new contents");
        assert_eq!(
            fs::read_to_string(&target).expect("target should survive failed overwrite"),
            "existing contents"
        );
        assert!(
            fs::metadata(&target).expect("metadata").permissions().readonly(),
            "read-only flag should be restored on failure"
        );

        drop(lock);
        let outcome = safe_rename(&source, &target, OverwritePolicy::Overwrite).expect("rename after unlock");
        assert_eq!(outcome, RenameOutcome::Renamed);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).expect("read replaced"), "new contents");
    }

    #[test]
    fn hard_link_to_source_respects_skip_and_error_policies() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("a.txt");
        let target = directory.path().join("b.txt");
        fs::write(&source, "a").expect("write");
        fs::hard_link(&source, &target).expect("hard link");

        assert!(paths_refer_to_same_file(&source, &target));

        let skip_outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("skip rename");
        assert_eq!(skip_outcome, RenameOutcome::SkippedExisting);
        assert!(source.exists(), "source hard link must stay under Skip");
        assert_eq!(fs::read_to_string(&target).expect("read"), "a");

        let error = safe_rename(&source, &target, OverwritePolicy::Error).expect_err("error rename");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(source.exists(), "source hard link must stay under Error");
    }

    #[test]
    fn cross_directory_hard_link_respects_overwrite_policy() {
        let directory = TempDir::new().expect("temp directory");
        let first_dir = directory.path().join("first");
        let second_dir = directory.path().join("second");
        fs::create_dir(&first_dir).expect("create first");
        fs::create_dir(&second_dir).expect("create second");
        let source = first_dir.join("a.txt");
        let target = second_dir.join("a.txt");
        fs::write(&source, "a").expect("write");
        fs::hard_link(&source, &target).expect("hard link");

        let skip_outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("skip rename");
        assert_eq!(skip_outcome, RenameOutcome::SkippedExisting);
        assert!(source.exists());

        let error = safe_rename(&source, &target, OverwritePolicy::Error).expect_err("error rename");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);

        let overwrite_outcome = safe_rename(&source, &target, OverwritePolicy::Overwrite).expect("overwrite rename");
        assert_eq!(overwrite_outcome, RenameOutcome::Renamed);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&target).expect("read"), "a");
    }

    #[test]
    fn symlink_pointing_to_target_respects_skip_policy() {
        let directory = TempDir::new().expect("temp directory");
        let target = directory.path().join("a.txt");
        let source = directory.path().join("link.txt");
        fs::write(&target, "important").expect("write");
        if !crate::test_support::create_symlink(&target, &source) {
            return;
        }

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("skip rename");
        assert_eq!(outcome, RenameOutcome::SkippedExisting);
        assert!(
            fs::symlink_metadata(&source)
                .expect("source meta")
                .file_type()
                .is_symlink()
        );
        assert!(
            !fs::symlink_metadata(&target)
                .expect("target meta")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).expect("read"), "important");
    }

    #[test]
    fn case_only_rename_works_with_external_hard_link() {
        let directory = TempDir::new().expect("temp directory");
        let other_dir = directory.path().join("other");
        fs::create_dir(&other_dir).expect("create other");
        let source = directory.path().join("Photo.JPG");
        let target = directory.path().join("Photo.jpg");
        let external_link = other_dir.join("Photo.JPG");
        fs::write(&source, "photo").expect("write");
        fs::hard_link(&source, &external_link).expect("hard link");

        let outcome = safe_rename(&source, &target, OverwritePolicy::Skip).expect("rename");
        assert!(matches!(outcome, RenameOutcome::Renamed | RenameOutcome::CaseRenamed));
        assert_eq!(fs::read_to_string(&target).expect("read"), "photo");
        assert_eq!(fs::read_to_string(&external_link).expect("read external"), "photo");
    }

    #[test]
    fn case_only_directory_rename_handles_trailing_slash() {
        let directory = TempDir::new().expect("temp directory");
        let source_dir = directory.path().join("Show");
        fs::create_dir(&source_dir).expect("create dir");
        fs::write(source_dir.join("episode.mkv"), "video").expect("write");

        let source_with_slash = PathBuf::from(format!("{}/", source_dir.display()));
        let target_with_slash = PathBuf::from(format!("{}/", directory.path().join("show").display()));

        let outcome = safe_rename(&source_with_slash, &target_with_slash, OverwritePolicy::Skip)
            .expect("case-only rename with trailing slash should succeed");
        assert!(matches!(outcome, RenameOutcome::Renamed | RenameOutcome::CaseRenamed));
        assert!(directory.path().join("show").join("episode.mkv").exists());
    }
}

#[cfg(test)]
mod test_target_reservations {
    use super::*;

    #[test]
    fn detects_repeated_and_case_variant_targets() {
        let mut reservations = TargetReservations::new();

        assert!(reservations.reserve(Path::new("dir/movie.x265.mp4")));
        assert!(!reservations.reserve(Path::new("dir/movie.x265.mp4")));
        assert!(!reservations.reserve(Path::new("dir/Movie.X265.mp4")));
        assert!(reservations.contains(Path::new("DIR/movie.x265.mp4")));
        assert!(reservations.reserve(Path::new("dir/other.mp4")));
    }

    #[test]
    fn detects_canonically_equivalent_targets() {
        let mut reservations = TargetReservations::new();
        let composed = Path::new("café/résumé.txt");
        let decomposed = Path::new("CAFE\u{301}/RE\u{301}SUME\u{301}.txt");

        assert!(reservations.reserve(composed));
        assert!(reservations.contains(decomposed));
        assert!(!reservations.reserve(decomposed));
        assert!(reservations.reserve(Path::new("café/resume.txt")));
    }
}

#[cfg(test)]
mod test_move_file_by_copy {
    use std::cell::Cell;
    #[cfg(windows)]
    use std::os::windows::fs::{FileTimesExt, MetadataExt};
    #[cfg(windows)]
    use std::time::{Duration, SystemTime};

    use super::*;

    use crate::test_support::TempTree;

    #[test]
    fn copies_reports_progress_and_removes_the_source() {
        let tree = TempTree::new();
        let source = tree.file_with("source/video.mkv", vec![3_u8; 3 * 1024 * 1024 + 17]);
        let destination = tree.dir("target").join("video.mkv");
        let reported = Cell::new(0_u64);

        let result = move_file_by_copy(
            &source,
            &destination,
            OverwritePolicy::Error,
            None,
            Some(&|bytes| {
                reported.set(reported.get() + bytes);
                true
            }),
        )
        .unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert_eq!(reported.get(), 3 * 1024 * 1024 + 17);
        assert!(!source.exists());
        assert_eq!(fs::metadata(&destination).unwrap().len(), 3 * 1024 * 1024 + 17);
        assert_eq!(tree.files(), vec!["target/video.mkv"]);
    }

    #[test]
    fn publishing_over_a_destination_that_appeared_keeps_the_source() {
        let tree = TempTree::new();
        let source = tree.file_with("source/link.txt", "source");
        let copy = tree.file_with("target/link.txt.move-tmp", "copy");
        let destination = tree.file_with("target/link.txt", "appeared meanwhile");

        let result = publish_copy(&copy, &source, &destination, OverwritePolicy::Skip).unwrap();

        assert_eq!(result, MoveResult::SkippedExisting);
        assert_eq!(
            tree.snapshot(),
            vec![
                "source/",
                "source/link.txt: source",
                "target/",
                "target/link.txt: appeared meanwhile",
            ]
        );
    }

    #[test]
    fn stopped_copy_keeps_the_source_and_leaves_no_partial_file() {
        let tree = TempTree::new();
        let source = tree.file_with("source/video.mkv", vec![5_u8; 3 * 1024 * 1024]);
        let destination = tree.dir("target").join("video.mkv");

        let error =
            move_file_by_copy(&source, &destination, OverwritePolicy::Error, None, Some(&|_| false)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::metadata(&source).unwrap().len(), 3 * 1024 * 1024);
        assert_eq!(tree.files(), vec!["source/video.mkv"]);
    }

    #[test]
    fn failed_verification_keeps_the_source_and_leaves_no_partial_file() {
        let tree = TempTree::new();
        let source = tree.file_with("source/notes.txt", "contents");
        let destination = tree.dir("target").join("notes.txt");
        let reject = |_: &Path, _: &Path| -> io::Result<()> { Err(io::Error::other("verification failed")) };

        let error = move_file_by_copy(&source, &destination, OverwritePolicy::Error, Some(&reject), None).unwrap_err();

        assert_eq!(error.to_string(), "verification failed");
        assert_eq!(tree.read("source/notes.txt"), "contents");
        assert_eq!(tree.files(), vec!["source/notes.txt"]);
    }

    #[test]
    fn skips_an_existing_destination_without_copying() {
        let tree = TempTree::new();
        let source = tree.file_with("source/notes.txt", "new");
        let destination = tree.file_with("target/notes.txt", "old");
        let reported = Cell::new(0_u64);

        let result = move_file_by_copy(
            &source,
            &destination,
            OverwritePolicy::Skip,
            None,
            Some(&|bytes| {
                reported.set(reported.get() + bytes);
                true
            }),
        )
        .unwrap();

        assert_eq!(result, MoveResult::SkippedExisting);
        assert_eq!(reported.get(), 0);
        assert_eq!(tree.read("source/notes.txt"), "new");
        assert_eq!(tree.read("target/notes.txt"), "old");
    }

    #[test]
    fn same_device_move_with_progress_renames_without_reporting() {
        let tree = TempTree::new();
        let source = tree.file_with("source/notes.txt", "contents");
        let destination = tree.dir("target").join("notes.txt");
        let calls = Cell::new(0_usize);

        let result = safe_move_file_with_progress(
            &source,
            &destination,
            OverwritePolicy::Error,
            None,
            Some(&|_| {
                calls.set(calls.get() + 1);
                true
            }),
        )
        .unwrap();

        assert_eq!(result, MoveResult::Renamed);
        assert_eq!(calls.get(), 0);
        assert_eq!(tree.read("target/notes.txt"), "contents");
    }

    #[test]
    fn publishing_staged_directory_over_appeared_destination_cleans_up_staging() {
        let tree = TempTree::new();
        let source = tree.file_with("source/link_placeholder", "source");
        tree.file_with("target/link.move-tmp/nested.txt", "staged");
        let staged_dir = tree.join("target/link.move-tmp");
        let destination = tree.file_with("target/link", "appeared meanwhile");

        let result = publish_copy(&staged_dir, &source, &destination, OverwritePolicy::Skip).unwrap();

        assert_eq!(result, MoveResult::SkippedExisting);
        assert!(!staged_dir.exists(), "staged directory should be removed");
        assert_eq!(tree.read("target/link"), "appeared meanwhile");
    }

    #[test]
    fn publishing_staged_directory_with_overwrite_replaces_existing_file() {
        let tree = TempTree::new();
        let source = tree.file_with("source/link_placeholder", "source");
        tree.file_with("target/link.move-tmp/nested.txt", "staged");
        let staged_dir = tree.join("target/link.move-tmp");
        let destination = tree.file_with("target/link", "old file");

        let result = publish_copy(&staged_dir, &source, &destination, OverwritePolicy::Overwrite).unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert!(!source.exists());
        assert!(!staged_dir.exists());
        assert_eq!(tree.read("target/link/nested.txt"), "staged");
    }

    #[test]
    fn failed_directory_publish_cleans_up_staging_directory() {
        let tree = TempTree::new();
        let source = tree.file_with("source/link_placeholder", "source");
        tree.file_with("target/link.move-tmp/nested.txt", "staged");
        let staged_dir = tree.join("target/link.move-tmp");
        let destination = tree.file_with("target/link", "existing");

        let error = publish_copy(&staged_dir, &source, &destination, OverwritePolicy::Error).unwrap_err();
        remove_staging_path(&staged_dir);

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            !staged_dir.exists(),
            "failed publish cleanup must remove staged directory"
        );
        assert_eq!(tree.read("source/link_placeholder"), "source");
        assert_eq!(tree.read("target/link"), "existing");
    }

    #[cfg(windows)]
    #[test]
    fn moves_directory_symlink_by_copy_and_removes_source_link() {
        let tree = TempTree::new();
        tree.file_with("real/episode.mkv", "video");
        let Some(source_link) = tree.try_symlink("real", "source/show_link") else {
            return;
        };
        let destination = tree.dir("target").join("show_link");

        let result = move_file_by_copy(&source_link, &destination, OverwritePolicy::Error, None, None).unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert!(fs::symlink_metadata(&source_link).is_err());
        assert_eq!(tree.read("real/episode.mkv"), "video");
        assert_eq!(tree.read("target/show_link/episode.mkv"), "video");
    }

    #[test]
    fn identical_source_and_destination_under_overwrite_is_unchanged() {
        let tree = TempTree::new();
        let file = tree.file_with("source/keep.txt", "original bytes");

        let result = move_file_by_copy(&file, &file, OverwritePolicy::Overwrite, None, None).unwrap();

        assert_eq!(result, MoveResult::Unchanged);
        assert_eq!(tree.read("source/keep.txt"), "original bytes");
        assert_eq!(tree.files(), vec!["source/keep.txt"]);
    }

    #[test]
    fn equivalent_spelling_missing_source_hard_link_and_case_only_rename() {
        let tree = TempTree::new();
        let source = tree.file_with("source/note.txt", "keep");
        let missing = tree.join("source/missing.txt");

        let missing_err = move_file_by_copy(&missing, &source, OverwritePolicy::Skip, None, None).unwrap_err();
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
        assert_eq!(tree.read("source/note.txt"), "keep");

        // Equivalent path spelling to the same directory entry must return Unchanged without staging.
        let dot_spelling = tree.join("source").join(".").join("note.txt");
        let same_entry = move_file_by_copy(&source, &dot_spelling, OverwritePolicy::Overwrite, None, None).unwrap();
        assert_eq!(same_entry, MoveResult::Unchanged);
        assert_eq!(tree.read("source/note.txt"), "keep");
        assert_eq!(tree.files(), vec!["source/note.txt"]);

        // Two distinct hard links to the same inode remain separate entries.
        let hard_link = tree.join("source/note-link.txt");
        fs::hard_link(&source, &hard_link).unwrap();
        let hard_link_skip = move_file_by_copy(&source, &hard_link, OverwritePolicy::Skip, None, None).unwrap();
        assert_eq!(hard_link_skip, MoveResult::SkippedExisting);
        assert!(source.exists() && hard_link.exists());

        let hard_link_overwrite =
            move_file_by_copy(&source, &hard_link, OverwritePolicy::Overwrite, None, None).unwrap();
        assert_eq!(hard_link_overwrite, MoveResult::CopiedAndRemoved);
        assert!(!source.exists());
        assert_eq!(tree.read("source/note-link.txt"), "keep");

        // On case-insensitive filesystems, a case-only change renames in place instead of deleting.
        if !directory_is_case_sensitive(tree.path()).unwrap() {
            let mixed = tree.file_with("source/Photo.JPG", "image");
            let lower = tree.join("source/photo.jpg");
            let case_result = move_file_by_copy(&mixed, &lower, OverwritePolicy::Overwrite, None, None).unwrap();
            assert_eq!(case_result, MoveResult::Renamed);
            assert_eq!(fs::read_to_string(&lower).unwrap(), "image");
            let names: Vec<String> = fs::read_dir(tree.join("source"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(names.iter().any(|name| name == "photo.jpg"), "{names:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn keeps_the_times_the_streams_and_the_attributes() {
        const HIDDEN: u32 = 0x2;
        const SYSTEM: u32 = 0x4;
        let tree = TempTree::new();
        let source = tree.file_with("source/show/episode.mkv", "content");
        let destination = tree.dir("target/show").join("episode.mkv");
        fs::write(format!("{}:Zone.Identifier", source.display()), "[ZoneTransfer]").unwrap();
        let created = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_100_000_000);
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(created).set_modified(modified))
            .unwrap();
        let status = std::process::Command::new("attrib")
            .args(["+h", "+s"])
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success());

        let result = move_file_by_copy(&source, &destination, OverwritePolicy::Error, None, None).unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert!(!source.exists());
        let metadata = fs::metadata(&destination).unwrap();
        assert_eq!(metadata.modified().unwrap(), modified);
        assert_eq!(metadata.created().unwrap(), created);
        assert_eq!(metadata.file_attributes() & (HIDDEN | SYSTEM), HIDDEN | SYSTEM);
        let stream = fs::read_to_string(format!("{}:Zone.Identifier", destination.display())).unwrap();
        assert_eq!(stream, "[ZoneTransfer]");
    }

    #[test]
    fn a_destination_link_to_the_source_is_replaced_by_the_file() {
        let tree = TempTree::new();
        let source = tree.file_with("source/file.txt", "content");
        tree.dir("target");
        if tree.try_symlink("source/file.txt", "target/link.txt").is_none() {
            return;
        }
        let destination = tree.join("target/link.txt");

        let result = move_file_by_copy(&source, &destination, OverwritePolicy::Overwrite, None, None).unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert!(!source.exists());
        assert!(fs::symlink_metadata(&destination).unwrap().is_file());
        assert_eq!(tree.read("target/link.txt"), "content");
    }

    #[test]
    fn replacing_source_during_copy_preserves_the_replacement_and_reports_error() {
        let tree = TempTree::new();
        let original = vec![b'A'; 2 * 1024 * 1024];
        let source = tree.file_with("source/report.bin", original.clone());
        let destination = tree.dir("target").join("report.bin");
        let replaced = Cell::new(false);

        let error = move_file_by_copy(
            &source,
            &destination,
            OverwritePolicy::Error,
            None,
            Some(&|_| {
                if !replaced.replace(true) {
                    let temp = tree.file_with("source/report.bin.new", b"replacement bytes");
                    fs::rename(&temp, &source).unwrap();
                }
                true
            }),
        )
        .expect_err("must not report a completed move when the source was replaced during copy");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&source).unwrap(), b"replacement bytes");
        assert_eq!(fs::read(&destination).unwrap(), original);
    }
}

#[cfg(test)]
mod test_copy_file_with_times {
    use super::*;

    use crate::test_support::TempTree;

    #[test]
    fn refuses_to_copy_a_file_onto_itself() {
        let tree = TempTree::new();
        let source = tree.file_with("file.txt", "original");

        let result = copy_file_with_times(&source, &source);

        assert_eq!(tree.read("file.txt"), "original");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_stopped_copy_leaves_an_existing_target_intact() {
        let tree = TempTree::new();
        let source = tree.file_with("source.bin", vec![7_u8; 3 * 1024 * 1024]);
        let target = tree.file_with("target.bin", "previous content");

        let error = copy_file_with_times_reporting(&source, &target, Some(&|_| false)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(tree.read("target.bin"), "previous content");
        assert_eq!(tree.files(), vec!["source.bin", "target.bin"]);
    }

    #[test]
    fn copying_over_an_existing_target_replaces_its_content() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "new");
        let target = tree.file_with("target.txt", "previous content");

        let bytes = copy_file_with_times(&source, &target).unwrap();

        assert_eq!(bytes, 3);
        assert_eq!(tree.read("target.txt"), "new");
        assert_eq!(tree.files(), vec!["source.txt", "target.txt"]);
    }

    #[test]
    fn refuses_to_copy_onto_a_hard_link_to_the_source() {
        let tree = TempTree::new();
        let source = tree.file_with("file.txt", "original");
        let target = tree.join("hardlink.txt");
        fs::hard_link(&source, &target).unwrap();

        let result = copy_file_with_times(&source, &target);

        assert_eq!(tree.read("file.txt"), "original");
        assert_eq!(tree.read("hardlink.txt"), "original");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn refuses_to_copy_through_a_symlink_to_the_source() {
        let tree = TempTree::new();
        let source = tree.file_with("file.txt", "original");
        let Some(target) = tree.try_symlink("file.txt", "symlink.txt") else {
            return;
        };

        let result = copy_file_with_times(&source, &target);

        assert_eq!(tree.read("file.txt"), "original");
        assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn truncates_a_distinct_existing_target() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "new");
        let target = tree.file_with("target.txt", "old and longer");

        assert_eq!(copy_file_with_times(&source, &target).unwrap(), 3);
        assert_eq!(tree.read("source.txt"), "new");
        assert_eq!(tree.read("target.txt"), "new");
    }

    #[test]
    fn refuses_to_copy_a_read_only_file_onto_itself_with_invalid_input() {
        let tree = TempTree::new();
        let readonly = tree.file_with("readonly.txt", "locked");
        let mut permissions = fs::metadata(&readonly).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&readonly, permissions).unwrap();

        let error = copy_file_with_times(&readonly, &readonly).unwrap_err();

        let mut writable = fs::metadata(&readonly).unwrap().permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "restoring write permission so temporary directory cleanup succeeds"
        )]
        writable.set_readonly(false);
        let _ = fs::set_permissions(&readonly, writable);

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(tree.read("readonly.txt"), "locked");
    }

    #[test]
    fn replaces_dangling_symlink_target_without_creating_referent() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "copied");
        tree.dir("referent_dir");
        let Some(dangling_in_existing_dir) = tree.try_symlink("referent_dir/should_not_exist.txt", "dangling.txt")
        else {
            return;
        };
        let Some(dangling_in_missing_dir) = tree.try_symlink("missing_dir/missing.txt", "broken.txt") else {
            return;
        };

        copy_file_with_times(&source, &dangling_in_existing_dir).unwrap();
        copy_file_with_times(&source, &dangling_in_missing_dir).unwrap();

        assert!(!fs::symlink_metadata(&dangling_in_existing_dir).unwrap().is_symlink());
        assert_eq!(tree.read("dangling.txt"), "copied");
        assert!(!tree.exists("referent_dir/should_not_exist.txt"));
        assert!(!fs::symlink_metadata(&dangling_in_missing_dir).unwrap().is_symlink());
        assert_eq!(tree.read("broken.txt"), "copied");
    }

    #[test]
    fn replaces_symlink_to_read_only_file_without_mutating_referent() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "replacement");
        let protected = tree.file_with("protected.txt", "keep");
        let mut permissions = fs::metadata(&protected).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&protected, permissions).unwrap();
        let Some(link_target) = tree.try_symlink("protected.txt", "target_link.txt") else {
            let mut writable = fs::metadata(&protected).unwrap().permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "restoring write permission so temporary directory cleanup succeeds"
            )]
            writable.set_readonly(false);
            let _ = fs::set_permissions(&protected, writable);
            return;
        };

        copy_file_with_times(&source, &link_target).unwrap();

        let protected_readonly = fs::metadata(&protected).unwrap().permissions().readonly();
        let mut writable = fs::metadata(&protected).unwrap().permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "restoring write permission so temporary directory cleanup succeeds"
        )]
        writable.set_readonly(false);
        let _ = fs::set_permissions(&protected, writable);

        assert!(protected_readonly, "referent file must stay read-only");
        assert_eq!(tree.read("protected.txt"), "keep");
        assert!(!fs::symlink_metadata(&link_target).unwrap().is_symlink());
        assert_eq!(tree.read("target_link.txt"), "replacement");
    }

    #[test]
    fn stopped_copy_preserves_read_only_permissions_on_existing_target() {
        let tree = TempTree::new();
        let source = tree.file_with("source.bin", vec![7_u8; 3 * 1024 * 1024]);
        let target = tree.file_with("target.bin", "keep");
        let mut permissions = fs::metadata(&target).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).unwrap();

        let error = copy_file_with_times_reporting(&source, &target, Some(&|_| false)).unwrap_err();

        let target_readonly = fs::metadata(&target).unwrap().permissions().readonly();
        let mut writable = fs::metadata(&target).unwrap().permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "restoring write permission so temporary directory cleanup succeeds"
        )]
        writable.set_readonly(false);
        let _ = fs::set_permissions(&target, writable);

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(target_readonly, "existing target must remain read-only on failed copy");
        assert_eq!(tree.read("target.bin"), "keep");
    }

    #[test]
    fn failed_staged_rename_restores_read_only_permissions_on_target() {
        let tree = TempTree::new();
        let missing_temporary = tree.join("missing.copy-tmp");
        let target = tree.file_with("target.txt", "keep");
        let mut permissions = fs::metadata(&target).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).unwrap();

        let error = replace_target_with_staged_copy(&missing_temporary, &target).unwrap_err();

        let target_readonly = fs::metadata(&target).unwrap().permissions().readonly();
        let mut writable = fs::metadata(&target).unwrap().permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "restoring write permission so temporary directory cleanup succeeds"
        )]
        writable.set_readonly(false);
        let _ = fs::set_permissions(&target, writable);

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            target_readonly,
            "failed rename must restore target read-only permissions"
        );
        assert_eq!(tree.read("target.txt"), "keep");
    }
}

#[cfg(test)]
mod test_copy_dir_recursive {
    use super::*;

    use crate::test_support::TempTree;
    use tempfile::TempDir;

    #[test]
    fn refuses_to_copy_onto_a_nested_hard_link_to_the_source() {
        let tree = TempTree::new();
        let source_file = tree.file_with("source/nested/file.txt", "original");
        let target_file = tree.dir("target/nested").join("file.txt");
        fs::hard_link(&source_file, &target_file).unwrap();

        let result = copy_dir_recursive(&tree.join("source"), &tree.join("target"));

        assert_eq!(tree.read("source/nested/file.txt"), "original");
        assert_eq!(tree.read("target/nested/file.txt"), "original");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn copies_nested_contents_and_modification_times() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        fs::create_dir_all(source.join("nested")).expect("create");
        fs::write(source.join("nested").join("file.txt"), "content").expect("write");
        let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(source.join("nested").join("file.txt"))
            .expect("open")
            .set_modified(old_time)
            .expect("set time");
        let target = directory.path().join("target");

        copy_dir_recursive(&source, &target).expect("copy");

        let copied = target.join("nested").join("file.txt");
        assert_eq!(fs::read_to_string(&copied).expect("read"), "content");
        assert_eq!(
            fs::metadata(&copied).expect("metadata").modified().expect("time"),
            old_time
        );
    }

    #[test]
    fn copies_read_only_files_and_keeps_modification_times() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("source");
        fs::create_dir_all(&source).expect("create");
        let source_file = source.join("readonly.txt");
        fs::write(&source_file, "readonly content").expect("write");
        let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(&source_file)
            .expect("open")
            .set_modified(old_time)
            .expect("set time");
        let mut permissions = fs::metadata(&source_file).expect("meta").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source_file, permissions).expect("set readonly");

        let target = directory.path().join("target");
        copy_dir_recursive(&source, &target).expect("copy read-only file");

        let copied = target.join("readonly.txt");
        assert_eq!(fs::read_to_string(&copied).expect("read"), "readonly content");
        let copied_meta = fs::metadata(&copied).expect("metadata");
        assert!(copied_meta.permissions().readonly());
        assert_eq!(copied_meta.modified().expect("time"), old_time);

        // Restore write permission so TempDir cleanup succeeds on all platforms.
        let mut writable = copied_meta.permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "clearing the read-only flag is intended here"
        )]
        writable.set_readonly(false);
        let _ = fs::set_permissions(&copied, writable.clone());
        let _ = fs::set_permissions(&source_file, writable);
    }

    #[test]
    fn refuses_to_copy_into_own_child() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("Show");
        fs::create_dir_all(source.join("Show")).expect("create");
        fs::write(source.join("episode.mkv"), "video").expect("write");

        let error = copy_dir_recursive(&source, &source.join("Show").join("Show")).expect_err("should fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!source.join("Show").join("Show").exists());
    }

    #[test]
    fn refuses_to_copy_onto_itself() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("Show");
        fs::create_dir_all(&source).expect("create");

        let error = copy_dir_recursive(&source, &source).expect_err("should fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn refuses_to_copy_into_itself_through_parent_dir_components() {
        let directory = TempDir::new().expect("temp directory");
        let source = directory.path().join("Show");
        fs::create_dir_all(&source).expect("create");
        fs::write(source.join("episode.mkv"), "video").expect("write");

        let via_missing_sibling = directory
            .path()
            .join("missing_dir")
            .join("..")
            .join("Show")
            .join("child");
        let error = copy_dir_recursive(&source, &via_missing_sibling).expect_err("should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!source.join("child").exists());

        let via_missing_child = source.join("missing_child").join("..");
        let error = copy_dir_recursive(&source, &via_missing_child).expect_err("should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

#[cfg(test)]
mod test_copy_dir_recursive_exclusive {
    use super::*;

    use crate::test_support::TempTree;

    #[test]
    fn exclusive_copy_rejects_existing_target_and_preserves_contents() {
        let tree = TempTree::new();
        tree.file_with("source/episode.mkv", "source data");
        tree.file_with("target/existing.mkv", "keep me");

        let error = copy_dir_recursive_exclusive(&tree.join("source"), &tree.join("target"))
            .expect_err("existing target must be rejected");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tree.read("target/existing.mkv"), "keep me");
        assert!(!tree.exists("target/episode.mkv"));
    }

    #[test]
    fn exclusive_contents_copy_rejects_file_and_nested_directory_collisions() {
        let tree = TempTree::new();
        tree.file_with("source/Episode.mkv", "second episode");
        tree.file_with("target/Episode.mkv", "first episode");

        let mut visited = HashSet::new();
        visited.insert(dunce::canonicalize(tree.join("source")).unwrap());
        let error = copy_dir_contents_exclusive(&tree.join("source"), &tree.join("target"), &mut visited)
            .expect_err("colliding file must abort");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tree.read("target/Episode.mkv"), "first episode");

        let dir_tree = TempTree::new();
        dir_tree.file_with("source/Sub/new.mkv", "new");
        dir_tree.file_with("target/Sub/existing.mkv", "existing");
        let mut dir_visited = HashSet::new();
        dir_visited.insert(dunce::canonicalize(dir_tree.join("source")).unwrap());
        let dir_error =
            copy_dir_contents_exclusive(&dir_tree.join("source"), &dir_tree.join("target"), &mut dir_visited)
                .expect_err("colliding nested directory must abort");
        assert_eq!(dir_error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(dir_tree.read("target/Sub/existing.mkv"), "existing");
        assert!(!dir_tree.exists("target/Sub/new.mkv"));
    }

    #[test]
    fn exclusive_contents_copy_rejects_case_colliding_entries_on_case_insensitive_fs() {
        let tree = TempTree::new();
        if directory_is_case_sensitive(tree.path()).unwrap() {
            return;
        }
        tree.file_with("source/Episode.mkv", "upper");
        tree.file_with("target/episode.mkv", "lower");

        let mut visited = HashSet::new();
        visited.insert(dunce::canonicalize(tree.join("source")).unwrap());
        let error = copy_dir_contents_exclusive(&tree.join("source"), &tree.join("target"), &mut visited)
            .expect_err("case collision must abort instead of overwriting");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tree.read("target/episode.mkv"), "lower");

        let nested = TempTree::new();
        nested.file_with("source/Season/a.mkv", "from upper");
        nested.file_with("target/season/b.mkv", "from lower");
        let mut nested_visited = HashSet::new();
        nested_visited.insert(dunce::canonicalize(nested.join("source")).unwrap());
        let nested_error =
            copy_dir_contents_exclusive(&nested.join("source"), &nested.join("target"), &mut nested_visited)
                .expect_err("case-colliding nested directory must abort");
        assert_eq!(nested_error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(nested.read("target/season/b.mkv"), "from lower");
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_contents_copy_rejects_colliding_symlink() {
        let tree = TempTree::new();
        std::os::unix::fs::symlink("new-target", tree.dir("source").join("link")).unwrap();
        std::os::unix::fs::symlink("old-target", tree.dir("target").join("link")).unwrap();

        let mut visited = HashSet::new();
        visited.insert(dunce::canonicalize(tree.join("source")).unwrap());
        let error = copy_dir_contents_exclusive(&tree.join("source"), &tree.join("target"), &mut visited)
            .expect_err("colliding symlink must abort");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_link(tree.join("target/link")).unwrap(),
            PathBuf::from("old-target")
        );
    }

    #[test]
    fn stage_dir_copy_skips_occupied_sibling_and_copies_cleanly() {
        let tree = TempTree::new();
        tree.file_with("source/nested/ep1.mkv", "video");
        tree.file_with(".target.stage/sentinel.txt", "do not touch");

        let staged = stage_dir_copy(&tree.join("source"), &tree.join("target"), "stage").expect("stage copy");
        assert_ne!(staged, tree.join(".target.stage"));
        assert_eq!(tree.read(".target.stage/sentinel.txt"), "do not touch");
        assert_eq!(fs::read_to_string(staged.join("nested/ep1.mkv")).unwrap(), "video");
    }

    #[test]
    fn stage_dir_copy_cleans_only_its_own_staging_dir_on_failure() {
        let tree = TempTree::new();
        tree.file_with(".target.stage/sentinel.txt", "do not touch");

        let error =
            stage_dir_copy(&tree.join("missing"), &tree.join("target"), "stage").expect_err("missing source must fail");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(tree.read(".target.stage/sentinel.txt"), "do not touch");
        assert_eq!(
            tree.snapshot(),
            [".target.stage/", ".target.stage/sentinel.txt: do not touch"]
        );
    }
}

#[cfg(test)]
mod test_write_atomically {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;

    use tempfile::TempDir;

    /// Mark the file at `path` read-only.
    #[cfg(windows)]
    fn make_read_only(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn replaces_a_read_only_file_and_keeps_it_read_only() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("notes.md");
        fs::write(&path, "old").unwrap();
        make_read_only(&path);

        write_atomically(&path, "new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(fs::metadata(&path).unwrap().permissions().readonly());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_write_leaves_a_read_only_file_unchanged_and_read_only() {
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;

        let directory = TempDir::new().unwrap();
        let path = directory.path().join("notes.md");
        fs::write(&path, "old").unwrap();
        make_read_only(&path);
        // A handle that does not share deletion keeps the rename from replacing the file.
        let open_handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();

        let result = write_atomically(&path, "new");
        drop(open_handle);

        assert!(result.is_err(), "the rename over an open file should fail");
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert!(
            fs::metadata(&path).unwrap().permissions().readonly(),
            "the file must stay read-only when the write fails"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_contents_and_leaves_no_temporary_file() {
        let directory = TempDir::new().expect("temp directory");
        let path = directory.path().join("notes.md");
        fs::write(&path, "old").expect("write");

        write_atomically(&path, "new").expect("write atomically");

        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        assert_eq!(fs::read_dir(directory.path()).expect("read dir").count(), 1);
    }

    #[test]
    fn writes_through_a_symbolic_link() {
        let directory = TempDir::new().expect("temp directory");
        let path = directory.path().join("notes.md");
        let link = directory.path().join("link.md");
        fs::write(&path, "old").expect("write");
        if !crate::test_support::create_symlink(&path, &link) {
            return;
        }

        write_atomically(&link, "new").expect("write atomically");

        assert!(fs::symlink_metadata(&link).expect("metadata").file_type().is_symlink());
        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        assert_eq!(fs::read_dir(directory.path()).expect("read dir").count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_permissions_and_symbolic_links() {
        let directory = TempDir::new().expect("temp directory");
        let path = directory.path().join("script.sh");
        let link = directory.path().join("link.sh");
        fs::write(&path, "old").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).expect("set mode");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");

        write_atomically(&link, "new").expect("write atomically");

        assert!(fs::symlink_metadata(&link).expect("metadata").file_type().is_symlink());
        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o750
        );
    }
}

#[cfg(test)]
mod test_file_reference {
    use super::*;
    use crate::test_support::TempTree;

    #[test]
    #[cfg(windows)]
    fn reference_is_kept_by_a_rename_and_differs_between_files() {
        let tree = TempTree::new();
        let video = tree.file("Movies/Inbox/movie.mkv");
        let other = tree.file("Movies/Inbox/other.mkv");
        let reference = file_reference(&video).unwrap();
        assert_ne!(file_reference(&other), Some(reference));

        let renamed = tree.dir("Movies/Sorted").join("Movie.2024.mkv");
        fs::rename(&video, &renamed).unwrap();
        assert_eq!(file_reference(&renamed), Some(reference));
    }

    #[test]
    #[cfg(windows)]
    fn directories_have_references_without_the_sequence_number() {
        let tree = TempTree::new();
        let folder = tree.dir("Photos/Trip");
        let reference = file_reference(&folder).unwrap();
        assert_eq!(reference >> 48, 0);
    }

    #[test]
    fn a_file_has_the_same_reference_and_identity_through_a_path_of_every_length() {
        for length in [246, 247, 248, 259, 260, 261, 300] {
            let tree = TempTree::new();
            let file = tree.file_with_path_length("deep", "clip.mkv", length, "contents");
            let link = tree.join("short.mkv");
            fs::hard_link(&file, &link).unwrap();

            assert_eq!(file_reference(&file), file_reference(&link), "{length}");
            assert_eq!(file_reference(&file).is_some(), cfg!(windows), "{length}");
            assert!(paths_refer_to_same_file(&file, &link), "{length}");
            assert_eq!(
                RegularFileIdentity::capture(&file).unwrap(),
                RegularFileIdentity::capture(&link).unwrap(),
                "{length}"
            );
        }
    }

    #[test]
    fn missing_path_has_no_reference() {
        let tree = TempTree::new();
        assert_eq!(file_reference(&tree.join("missing.mp4")), None);
    }

    #[test]
    fn zero_file_index_with_nonzero_volume_serial_is_rejected() {
        assert!(!has_valid_windows_file_id((0, 0, 0)));
        assert!(!has_valid_windows_file_id((0xABCD_1234, 0, 0)));
        assert!(!same_windows_file_id((0xABCD_1234, 0, 0), (0xABCD_1234, 0, 0)));
        assert_eq!(windows_file_reference((0xABCD_1234, 0, 0)), None);

        assert!(has_valid_windows_file_id((0xABCD_1234, 0, 42)));
        assert!(has_valid_windows_file_id((0xABCD_1234, 1, 0)));
        assert!(same_windows_file_id((0xABCD_1234, 0, 42), (0xABCD_1234, 0, 42)));
        assert_eq!(
            windows_file_reference((0xABCD_1234, 0x0005_0001, 2)),
            Some((1_u64 << 32) | 2)
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn other_platforms_have_no_references() {
        let tree = TempTree::new();
        assert_eq!(file_reference(&tree.file("movie.mkv")), None);
    }
}

#[cfg(test)]
mod test_file_handling_mutation_gaps {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn check_destination_parents_validates_descendants_files_symlinks_and_missing_dirs() {
        let tree = TempTree::new();
        tree.dir("real_parent");
        tree.file_with("blocking_file", "x");

        assert!(check_destination_parents(tree.path(), &tree.join("real_parent/child.txt")).is_ok());
        assert!(check_destination_parents(tree.path(), &tree.join("not_created_yet/child.txt")).is_ok());
        assert!(check_destination_parents(tree.path(), tree.path()).is_err());

        let file_parent_err = check_destination_parents(tree.path(), &tree.join("blocking_file/child.txt"))
            .expect_err("regular file parent must fail");
        assert_eq!(file_parent_err.kind(), io::ErrorKind::NotADirectory);

        #[cfg(unix)]
        {
            let link_dir = tree.join("link_parent");
            symlink(tree.join("real_parent"), &link_dir).unwrap();
            let link_err = check_destination_parents(tree.path(), &link_dir.join("child.txt"))
                .expect_err("symlink parent must fail");
            assert_eq!(link_err.kind(), io::ErrorKind::NotADirectory);
        }
    }

    #[cfg(windows)]
    #[test]
    fn check_destination_parents_rejects_a_junction_and_a_directory_symlink_parent() {
        let tree = TempTree::new();
        tree.file_with("real_parent/nested/existing.txt", "x");
        let junction = tree.join("junction_parent");
        crate::test_support::create_junction(&tree.join("real_parent"), &junction);

        let junction_error = check_destination_parents(tree.path(), &junction.join("child.txt"))
            .expect_err("a junction parent must fail");
        assert_eq!(junction_error.kind(), io::ErrorKind::NotADirectory);
        let nested_error = check_destination_parents(tree.path(), &junction.join(r"nested\child.txt"))
            .expect_err("a junction further up the path must fail");
        assert_eq!(nested_error.kind(), io::ErrorKind::NotADirectory);
        assert!(check_destination_parents(tree.path(), &tree.join(r"real_parent\nested\child.txt")).is_ok());

        // Creating a symlink needs Developer Mode or an elevated process.
        if let Some(link) = tree.try_symlink("real_parent", "link_parent") {
            let link_error = check_destination_parents(tree.path(), &link.join("child.txt"))
                .expect_err("a directory symlink parent must fail");
            assert_eq!(link_error.kind(), io::ErrorKind::NotADirectory);
        }
    }

    #[test]
    fn copy_file_with_times_rejects_existing_directory_target_and_same_canonical_path() {
        let tree = TempTree::new();
        tree.file_with("source.txt", "hello");
        tree.dir("existing_dir");

        let err = copy_file_with_times(&tree.join("source.txt"), &tree.join("existing_dir")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);

        assert!(paths_refer_to_same_file_by_canonical_path(
            &tree.join("source.txt"),
            &tree.join("source.txt")
        ));
        assert!(!paths_refer_to_same_file_by_canonical_path(
            &tree.join("source.txt"),
            &tree.join("missing.txt")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_resolution_and_copy_symlink_preserve_target() {
        let tree = TempTree::new();
        tree.file_with("target.txt", "data");
        let link_a = tree.join("link_a");
        let link_b = tree.join("link_b");
        symlink("target.txt", &link_a).unwrap();

        let resolved = resolve_symlink_target(&link_a).unwrap();
        assert_eq!(resolved, tree.join("target.txt"));

        let mut visited = HashSet::new();
        copy_symlink(&link_a, &link_b, &mut visited).unwrap();
        assert_eq!(fs::read_link(&link_b).unwrap(), PathBuf::from("target.txt"));
    }
}

#[cfg(test)]
mod test_verified_regular_file_disposal {
    use std::cell::Cell;
    use std::time::{Duration, SystemTime};

    use crate::test_support::TempTree;

    use super::*;

    #[test]
    fn disposes_unchanged_regular_file_and_cleans_staging_dir() {
        let tree = TempTree::new();
        let file = tree.file_with("clip.mp4", "video bytes");
        let identity = RegularFileIdentity::capture(&file).unwrap();

        let disposed = Cell::new(false);
        dispose_verified_regular_file_with(&file, identity, |staged| {
            disposed.set(true);
            assert_ne!(staged, file.as_path());
            assert_eq!(fs::read_to_string(staged).unwrap(), "video bytes");
            fs::remove_file(staged)
        })
        .unwrap();

        assert!(disposed.get());
        assert_eq!(tree.snapshot(), Vec::<String>::new());
    }

    #[test]
    fn disposes_of_files_at_every_path_length() {
        // The staging directory repeats the name, so it reaches the length limit of Windows before the file does.
        let name = "Some.Television.Show.S01E01.The.Long.Episode.Title.1080p.WEB-DL.DDP5.1.H.265-GROUP.mkv";
        for length in [180, 200, 230, 246, 247, 248, 259, 260, 261, 300] {
            let tree = TempTree::new();
            let file = tree.file_with_path_length("show", name, length, "video bytes");
            let identity = RegularFileIdentity::capture(&file).unwrap();
            let directories = tree.dirs();

            dispose_verified_regular_file_with(&file, identity, |staged| fs::remove_file(staged))
                .unwrap_or_else(|error| panic!("{length}: {error}"));

            assert_eq!(tree.files(), Vec::<String>::new(), "{length}");
            assert_eq!(tree.dirs(), directories, "{length}");
        }
    }

    #[test]
    fn rejects_directory_symlink_and_same_size_same_mtime_replacement() {
        let tree = TempTree::new();
        let path = tree.file_with("victim.mp4", "123456");
        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        let identity = RegularFileIdentity::capture(&path).unwrap();

        // Replace with a brand-new regular file having the exact same size and modification time.
        let replacement = tree.file_with("replacement.mp4", "654321");
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(fixed_time)
            .unwrap();
        fs::remove_file(&path).unwrap();
        fs::rename(&replacement, &path).unwrap();

        let err = dispose_verified_regular_file_with(&path, identity, |_| {
            panic!("disposer must not run for a different file")
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(tree.read("victim.mp4"), "654321");

        // Replace with a populated directory.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("child.txt"), "keep").unwrap();
        let dir_err =
            dispose_verified_regular_file_with(&path, identity, |_| panic!("disposer must not run for a directory"))
                .unwrap_err();
        assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(path.join("child.txt")).unwrap(), "keep");
        assert_eq!(
            trash_or_delete_file(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Replace with a symlink.
        #[cfg(unix)]
        {
            fs::remove_dir_all(&path).unwrap();
            let target = tree.file_with("real.mp4", "123456");
            std::os::unix::fs::symlink(&target, &path).unwrap();
            let link_err =
                dispose_verified_regular_file_with(&path, identity, |_| panic!("disposer must not run for a symlink"))
                    .unwrap_err();
            assert_eq!(link_err.kind(), io::ErrorKind::InvalidInput);
            assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
            assert_eq!(
                trash_or_delete_file(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn rejects_in_place_modification_of_same_inode() {
        let tree = TempTree::new();
        let path = tree.file_with("clip.mp4", "short");
        let identity = RegularFileIdentity::capture(&path).unwrap();

        fs::write(&path, "longer content written in place").unwrap();
        let err = dispose_verified_regular_file_with(&path, identity, |_| {
            panic!("disposer must not run after in-place modification")
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(tree.read("clip.mp4"), "longer content written in place");
    }

    #[test]
    fn restores_swapped_directory_caught_after_precheck_and_preserves_on_rollback_conflict() {
        let tree = TempTree::new();
        let path = tree.file_with("clip.mp4", "original");
        let identity = RegularFileIdentity::capture(&path).unwrap();

        // Simulate a swap occurring after the initial pre-check and right before staging rename.
        let err = dispose_verified_regular_file_with_hooks(
            &path,
            identity,
            || {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
                fs::write(path.join("important.txt"), "do not lose").unwrap();
            },
            |_| panic!("disposer must not run on staged mismatch"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&path).unwrap().is_dir());
        assert_eq!(fs::read_to_string(path.join("important.txt")).unwrap(), "do not lose");

        // Now simulate a disposer failure with a concurrent replacement occupying the original path.
        let tree2 = TempTree::new();
        let file2 = tree2.file_with("clip.mp4", "original");
        let identity2 = RegularFileIdentity::capture(&file2).unwrap();
        let err2 = dispose_verified_regular_file_with(&file2, identity2, |_| {
            fs::write(&file2, "new occupant").unwrap();
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "trash unavailable"))
        })
        .unwrap_err();
        assert_eq!(err2.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tree2.read("clip.mp4"), "new occupant");
        assert!(err2.to_string().contains("preserved entry at"));
    }
}

/// Tests on a FAT or exFAT volume, whose file IDs follow the directory entry instead of the file.
///
/// They run when the `CLI_TOOLS_TEST_FAT_VOLUME` environment variable names the root of such a volume,
/// for example "E:\", and pass without doing anything when it is not set.
/// Each test works inside a uniquely named directory or file that it creates on the volume and removes again.
#[cfg(test)]
#[cfg(windows)]
mod test_fat_volume {
    use std::time::{SystemTime, UNIX_EPOCH};

    use tempfile::TempDir;

    use crate::test_support::TempTree;

    use super::*;

    /// Environment variable naming the root of a FAT or exFAT volume the tests may write to.
    const FAT_VOLUME_VARIABLE: &str = "CLI_TOOLS_TEST_FAT_VOLUME";

    /// A file directly in the volume root, removed when dropped.
    struct RootFile {
        path: PathBuf,
    }

    impl Drop for RootFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    /// The configured volume root, or `None` when the tests are not enabled.
    fn fat_volume_root() -> Option<PathBuf> {
        let root = std::env::var_os(FAT_VOLUME_VARIABLE)?;
        (!root.is_empty()).then(|| PathBuf::from(root))
    }

    /// Create a uniquely named scratch directory on the volume, removed when dropped.
    fn fat_scratch_directory() -> Option<TempDir> {
        let root = fat_volume_root()?;
        Some(
            tempfile::Builder::new()
                .prefix("cli-tools-fat-test-")
                .tempdir_in(root)
                .unwrap(),
        )
    }

    /// Create a uniquely named file with `content` directly in the volume root.
    fn fat_root_file(content: &str) -> Option<RootFile> {
        let root = fat_volume_root()?;
        let nanoseconds = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = root.join(format!("cli-tools-fat-test-{}-{nanoseconds}.tmp", std::process::id()));
        fs::write(&path, content).unwrap();
        Some(RootFile { path })
    }

    #[test]
    fn verified_disposal_removes_a_file_in_a_directory() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let file = scratch.path().join("clip.mp4");
        fs::write(&file, "video bytes").unwrap();
        let identity = RegularFileIdentity::capture(&file).unwrap();

        dispose_verified_regular_file_with(&file, identity, remove_file_or_symlink).unwrap();

        assert!(!file.exists());
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn verified_disposal_removes_a_file_in_the_volume_root() {
        let Some(file) = fat_root_file("video bytes") else {
            return;
        };
        let identity = RegularFileIdentity::capture(&file.path).unwrap();

        dispose_verified_regular_file_with(&file.path, identity, remove_file_or_symlink).unwrap();

        assert!(!file.path.exists());
    }

    #[test]
    fn verified_disposal_refuses_a_file_replaced_before_staging() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let file = scratch.path().join("clip.mp4");
        fs::write(&file, "video bytes").unwrap();
        let identity = RegularFileIdentity::capture(&file).unwrap();

        let error = dispose_verified_regular_file_with_hooks(
            &file,
            identity,
            || {
                fs::remove_file(&file).unwrap();
                fs::write(&file, "a longer replacement").unwrap();
            },
            |_| panic!("disposer must not run on a replaced file"),
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&file).unwrap(), "a longer replacement");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    }

    #[test]
    fn copy_move_to_another_volume_removes_the_source() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let source = scratch.path().join("clip.mp4");
        fs::write(&source, "video bytes").unwrap();
        let destination_tree = TempTree::new();
        let destination = destination_tree.path().join("clip.mp4");

        let result = move_file_by_copy(&source, &destination, OverwritePolicy::Error, None, None).unwrap();

        assert_eq!(result, MoveResult::CopiedAndRemoved);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "video bytes");
        assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 0);
    }

    #[test]
    fn same_entry_checks_work_in_the_volume_root() {
        let Some(file) = fat_root_file("video bytes") else {
            return;
        };
        let name = file.path.file_name().unwrap().to_string_lossy().to_uppercase();
        let other_spelling = file.path.with_file_name(name);

        assert!(paths_refer_to_same_entry(&file.path, &other_spelling));
        assert!(paths_refer_to_same_file(&file.path, &other_spelling));
    }
}

#[cfg(all(test, windows))]
mod test_rename_without_replacing {
    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn an_existing_target_is_kept() {
        let tree = TempTree::new();
        let source = tree.file_with("one.txt", "one");
        let target = tree.file_with("two.txt", "two");
        let directory = tree.dir("directory");
        for existing in [&target, &directory] {
            let error = rename_without_replacing(&source, existing).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read_to_string(source).unwrap(), "one");
        assert_eq!(fs::read_to_string(target).unwrap(), "two");
        assert!(directory.is_dir());
    }

    #[test]
    fn long_paths_read_only_files_and_directories_are_renamed() {
        let tree = TempTree::new();
        let deep = tree.path().join("deep directory name/".repeat(20));
        fs::create_dir_all(&deep).unwrap();
        let source = tree.file_with("one.txt", "one");
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions.clone()).unwrap();
        let target = deep.join("Two \u{e4}.txt");
        rename_without_replacing(&source, &target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "one");
        #[expect(clippy::permissions_set_readonly_false, reason = "the tree is deleted afterwards")]
        permissions.set_readonly(false);
        fs::set_permissions(&target, permissions).unwrap();

        rename_without_replacing(&tree.path().join("deep directory name"), &tree.join("moved")).unwrap();
        assert!(tree.exists("moved") && !tree.exists("deep directory name"));
    }

    #[test]
    fn a_missing_source_is_not_found() {
        let tree = TempTree::new();
        let error = rename_without_replacing(&tree.join("missing"), &tree.join("target")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}

#[cfg(test)]
mod test_paths_refer_to_same_file {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn paths_refer_to_same_file_for_same_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, "content").unwrap();

        assert!(paths_refer_to_same_file(&path, &path));
    }

    #[test]
    fn paths_refer_to_same_file_for_equivalent_paths() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, "content").unwrap();
        let equivalent = dir.path().join(".").join("test.txt");

        assert!(paths_refer_to_same_file(&path, &equivalent));
    }

    #[test]
    fn paths_refer_to_same_file_returns_false_for_different_paths() {
        let dir = tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        std::fs::write(&left, "left").unwrap();
        std::fs::write(&right, "right").unwrap();

        assert!(!paths_refer_to_same_file(&left, &right));
    }

    #[test]
    fn missing_paths_do_not_refer_to_same_file() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let missing_left = temp_directory.path().join("missing-left");
        let missing_right = temp_directory.path().join("missing-right");

        assert!(!paths_refer_to_same_file(&missing_left, &missing_right));
    }
}

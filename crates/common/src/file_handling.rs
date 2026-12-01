//! Safe file handling shared by the tools that rename, move, and copy files.
//!
//! Provides same file detection, case only rename detection,
//! a collision aware rename that never replaces a different file unless asked to,
//! destination reservations for detecting collisions within one batch,
//! atomic file writes, and a recursive directory copy that refuses to copy a directory into itself.
//! Cross device moves can report their copy progress through [`CopyProgress`].
//! Completed moves and removals can be recorded as [`PathChange`] values for updating file indexes,
//! and [`file_reference`] reads the NTFS file reference those indexes store.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
use std::path::{Component, Path, PathBuf};

use crate::{append_extension_to_path, into_nfc};

mod path_change;
mod progress_copy;

pub use path_change::PathChange;
pub use progress_copy::CopyProgress;

/// Mask of the 48-bit MFT record number in an NTFS file reference, without the 16-bit sequence number.
#[cfg(any(windows, test))]
const FILE_REFERENCE_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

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

/// Check whether two paths refer to the same filesystem entry.
///
/// Symbolic links are followed, so a link and its target count as the same file.
/// Paths that do not exist never refer to the same file unless they are identical.
#[must_use]
pub fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }

    paths_refer_to_same_file_by_metadata(left, right) || paths_refer_to_same_file_by_canonical_path(left, right)
}

/// Check whether the target only changes the capitalization of the source file name.
///
/// Both paths must share the same parent directory,
/// and the file names must differ but be equal after Unicode lowercasing.
/// Names that are not valid UTF-8 never count as a case only change.
#[must_use]
pub fn is_case_only_change(source: &Path, target: &Path) -> bool {
    if source.parent() != target.parent() {
        return false;
    }
    let (Some(source_name), Some(target_name)) = (
        source.file_name().and_then(|name| name.to_str()),
        target.file_name().and_then(|name| name.to_str()),
    ) else {
        return false;
    };

    source_name != target_name && source_name.to_lowercase() == target_name.to_lowercase()
}

/// Check whether a directory lives on a case-sensitive file system.
///
/// Creates and removes a small probe file inside the directory.
///
/// # Errors
/// Returns an error if the probe file cannot be created or removed.
pub fn directory_is_case_sensitive(directory: &Path) -> io::Result<bool> {
    let mut counter: u32 = 0;
    loop {
        let lower_name = if counter == 0 {
            ".case-probe.tmp".to_string()
        } else {
            format!(".case-probe.{counter}.tmp")
        };
        let upper_name = lower_name.to_uppercase();
        let lower_path = directory.join(&lower_name);
        let upper_path = directory.join(&upper_name);
        if fs::symlink_metadata(&upper_path).is_ok() {
            counter = counter.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::AlreadyExists, "Exhausted case sensitivity probe names")
            })?;
            continue;
        }
        match fs::OpenOptions::new().write(true).create_new(true).open(&lower_path) {
            Ok(probe_file) => {
                drop(probe_file);
                let case_sensitive = fs::symlink_metadata(&upper_path).is_err();
                fs::remove_file(&lower_path)?;
                return Ok(case_sensitive);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                counter = counter.checked_add(1).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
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
/// The existence check and the rename are separate system calls,
/// so a file created at the target in between can still be replaced.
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

    fs::rename(source, target)?;
    Ok(RenameOutcome::Renamed)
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
    if let Ok(target_meta) = fs::symlink_metadata(destination) {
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

    let source_meta = fs::symlink_metadata(source)?;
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

    let (temp_file, temp_path) = create_unique_sibling_file(destination, "move-tmp", None)?;
    drop(temp_file);
    let copy_result = (|| -> io::Result<MoveResult> {
        copy_file_with_times_reporting(source, &temp_path, progress)?;
        if let Some(verify) = verify_copy {
            verify(source, &temp_path)?;
        }
        publish_copy(&temp_path, source, destination, policy)
    })();
    if copy_result.is_err() {
        remove_staging_path(&temp_path);
    }
    copy_result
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

/// Replace the contents of a file without ever leaving it partly written.
///
/// The new contents go to a temporary file next to the target, which takes the permissions of the target
/// and is then renamed over it, so an interrupted write leaves the original file as it was.
/// The temporary file is not synced to disk before the rename,
/// since the rename alone protects against interrupted runs.
/// On macOS a sync is a full device flush that takes milliseconds per file,
/// which would dominate the run time of tools that rewrite thousands of files.
/// A symbolic link is resolved first, so the file it points to is updated and the link stays a link.
///
/// # Errors
/// Returns an error if the temporary file cannot be written or renamed over the target.
pub fn write_atomically(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let target = if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        dunce::canonicalize(path).or_else(|_| resolve_symlink_target(path))?
    } else {
        path.to_path_buf()
    };
    let target_permissions = fs::metadata(&target).ok().map(|metadata| metadata.permissions());

    let (mut temp_file, temporary) = create_unique_sibling_file(&target, "tmp", target_permissions.as_ref())?;
    let result = (|| {
        temp_file.write_all(contents.as_ref())?;
        drop(temp_file);
        if let Some(ref permissions) = target_permissions {
            #[cfg(windows)]
            if permissions.readonly() {
                let mut writable = permissions.clone();
                #[expect(
                    clippy::permissions_set_readonly_false,
                    reason = "clearing the read-only flag is intended here"
                )]
                writable.set_readonly(false);
                let _ = fs::set_permissions(&target, writable);
            }
            fs::set_permissions(&temporary, permissions.clone())?;
        }
        fs::rename(&temporary, &target)
    })();
    if result.is_err() {
        if let Ok(metadata) = fs::metadata(&temporary) {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                #[expect(
                    clippy::permissions_set_readonly_false,
                    reason = "clearing the read-only flag is intended here"
                )]
                permissions.set_readonly(false);
                let _ = fs::set_permissions(&temporary, permissions);
            }
        }
        let _ = fs::remove_file(&temporary);
    }
    result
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

/// Recursively copy a directory and its contents, keeping file modification times.
///
/// Symbolic links are recreated as links on Unix instead of being followed.
///
/// # Errors
/// Returns an `InvalidInput` error without copying anything when the target is the source
/// or lies inside it, since the copy would never finish.
/// Otherwise returns an error if directory creation, reading, or file copying fails.
pub fn copy_dir_recursive(source: &Path, target: &Path) -> io::Result<()> {
    let canonical_source = dunce::canonicalize(source)?;
    let canonical_target = canonicalize_existing_prefix(target)?;
    if canonical_target.starts_with(&canonical_source) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Cannot copy directory {} into itself at {}",
                source.display(),
                target.display()
            ),
        ));
    }

    let mut visited = HashSet::new();
    visited.insert(canonical_source);
    copy_dir_contents(source, target, &mut visited)
}

/// Copy one file, keeping its permissions and modification time.
///
/// The modification time is applied before read-only permissions so copying read-only files succeeds.
/// An existing target is replaced through a temporary sibling only once the copy is complete,
/// so a failed copy removes any new file and leaves a pre-existing target intact.
///
/// # Errors
/// Returns `InvalidInput` if the source and target refer to the same file.
/// Also returns an error if the copy fails or the metadata cannot be read or applied.
pub fn copy_file_with_times(source: &Path, target: &Path) -> io::Result<u64> {
    copy_file_with_times_reporting(source, target, None)
}

/// Return a path next to `path` with the given extension appended that does not exist yet.
///
/// Useful for temporary files that are renamed over the final path once complete.
#[must_use]
pub fn unique_sibling_path(path: &Path, extension: &str) -> PathBuf {
    let mut candidate = append_extension_to_path(path, extension);
    let mut counter = 1_u32;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = append_extension_to_path(path, format!("{counter}.{extension}"));
        let Some(next) = counter.checked_add(1) else {
            break;
        };
        counter = next;
    }
    candidate
}

/// Return the NTFS file reference of an existing path, the MFT record number the filefind index stores.
///
/// The 16-bit sequence number is masked out,
/// matching the references the USN journal and the MFT enumeration report.
/// A final symbolic link is not followed.
/// Returns `None` when the path cannot be opened, and on platforms other than Windows.
#[must_use]
#[cfg_attr(
    not(windows),
    expect(clippy::missing_const_for_fn, reason = "the Windows body calls a non-const function")
)]
pub fn file_reference(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        windows_file_identity(path, false).and_then(|(id, _)| windows_file_reference(id))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Check whether two existing paths name the same directory entry without following a final symbolic link.
///
/// Two hard links to the same inode in different directories
/// or under different names in the same directory are separate directory entries,
/// so this returns `false` for them.
/// Two spellings of the same directory entry on a case-insensitive
/// or Unicode-normalizing file system return `true`.
#[must_use]
pub fn paths_refer_to_same_entry(left: &Path, right: &Path) -> bool {
    if left == right {
        return fs::symlink_metadata(left).is_ok();
    }

    let (Some(left_parent), Some(right_parent)) = (parent_dir_for_comparison(left), parent_dir_for_comparison(right))
    else {
        return false;
    };
    if !paths_refer_to_same_file(left_parent, right_parent) {
        return false;
    }

    let Some((is_directory, link_count)) = same_entry_metadata_without_following(left, right) else {
        return false;
    };

    let (Some(left_name), Some(right_name)) = (left.file_name(), right.file_name()) else {
        return false;
    };
    if left_name == right_name {
        return true;
    }

    if !is_directory && link_count > 1 && directory_has_both_entries(left_parent, left_name, right_name) {
        return false;
    }

    true
}

/// Publish a finished copy at `destination` respecting `policy`, and remove `source` once it is published.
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

/// Create a brand-new hidden sibling directory next to `target` without colliding with existing entries.
fn create_unique_sibling_directory(target: &Path, extension: &str) -> io::Result<PathBuf> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let base_name = target.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Target has no file name: {}", target.display()),
        )
    })?;
    let mut counter: u32 = 0;
    loop {
        let mut directory_name = OsString::from(".");
        directory_name.push(base_name);
        if counter == 0 {
            directory_name.push(".");
            directory_name.push(extension);
        } else {
            directory_name.push(format!(".{counter}.{extension}"));
        }
        let candidate = parent.join(directory_name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                counter = counter.checked_add(1).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Remove a regular file or symbolic link without following it.
///
/// Windows represents directory symlinks as directory reparse points that must be unlinked with `remove_dir`
/// rather than `remove_file`.
fn remove_file_or_symlink(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;

        if fs::symlink_metadata(path)?.file_type().is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}

/// Remove a temporary staging file, symlink, or directory on rollback or skip.
fn remove_staging_path(path: &Path) {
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

/// Resolve the destination path of a symlink when canonicalization fails, such as for a dangling link.
fn resolve_symlink_target(link_path: &Path) -> io::Result<PathBuf> {
    let raw_target = fs::read_link(link_path)?;
    if raw_target.is_absolute() {
        Ok(raw_target)
    } else {
        Ok(link_path.parent().unwrap_or_else(|| Path::new(".")).join(raw_target))
    }
}

/// Create a brand-new sibling temporary file with `O_EXCL` semantics so concurrent writers cannot collide.
fn create_unique_sibling_file(
    target: &Path,
    extension: &str,
    target_permissions: Option<&fs::Permissions>,
) -> io::Result<(fs::File, PathBuf)> {
    let mut counter: u32 = 0;
    loop {
        let candidate = if counter == 0 {
            append_extension_to_path(target, extension)
        } else {
            append_extension_to_path(target, format!("{counter}.{extension}"))
        };
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(permissions) = target_permissions {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // Ensure the file starts at least as restrictive as the target while remaining writable during staging.
            options.mode(permissions.mode() | 0o200);
        }
        #[cfg(not(unix))]
        let _ = target_permissions;
        match options.open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                counter = counter.checked_add(1).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Copy directory contents after the caller has checked that the target is outside the source.
fn copy_dir_contents(source: &Path, target: &Path, visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    fs::create_dir_all(target)?;

    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            copy_dir_contents(&source_path, &target_path, visited)?;
        } else if file_type.is_symlink() {
            copy_symlink(&source_path, &target_path, visited)?;
        } else if file_type.is_file() {
            copy_file_with_times(&source_path, &target_path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Cannot copy special file: {}", source_path.display()),
            ));
        }
    }

    Ok(())
}

/// Copy one file like [`copy_file_with_times`], reporting the copied bytes to `progress` when provided.
fn copy_file_with_times_reporting(source: &Path, target: &Path, progress: Option<CopyProgress<'_>>) -> io::Result<u64> {
    let mut source_file = fs::File::open(source)?;
    let metadata = source_file.metadata()?;
    let modified = metadata.modified()?;
    let permissions = metadata.permissions();

    if paths_refer_to_same_file(source, target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Cannot copy {} onto the same file at {}",
                source.display(),
                target.display()
            ),
        ));
    }

    let target_existed = match fs::symlink_metadata(target) {
        Ok(target_meta) if target_meta.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("Cannot copy file onto existing directory: {}", target.display()),
            ));
        }
        Ok(_) => true,
        Err(_) => false,
    };

    // An existing target (including a dangling symlink) is staged through a sibling temporary file
    // without opening or mutating the target before the copy finishes.
    let (mut written_file, temporary_path) = if target_existed {
        let (temporary_file, temporary_path) = create_unique_sibling_file(target, "copy-tmp", None)?;
        (temporary_file, Some(temporary_path))
    } else {
        match fs::OpenOptions::new().write(true).create_new(true).open(target) {
            Ok(target_file) => {
                #[cfg(unix)]
                let same_file = same_unix_file_identity(&metadata, &target_file.metadata()?);
                #[cfg(windows)]
                let same_file = {
                    use std::os::windows::io::AsRawHandle;

                    let (source_id, _) = windows_file_information(source_file.as_raw_handle())?;
                    let (target_id, _) = windows_file_information(target_file.as_raw_handle())?;
                    same_windows_file_id(source_id, target_id)
                };
                #[cfg(not(any(unix, windows)))]
                let same_file = paths_refer_to_same_file(source, target);
                if same_file {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Cannot copy {} onto the same file at {}",
                            source.display(),
                            target.display()
                        ),
                    ));
                }
                (target_file, None)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let (temporary_file, temporary_path) = create_unique_sibling_file(target, "copy-tmp", None)?;
                (temporary_file, Some(temporary_path))
            }
            Err(error) => return Err(error),
        }
    };
    let written_path = temporary_path.as_deref().unwrap_or(target);

    let copy_result = (|| -> io::Result<u64> {
        let bytes = match progress {
            Some(progress) => progress_copy::copy_with_progress(&mut source_file, &mut written_file, progress)?,
            None => io::copy(&mut source_file, &mut written_file)?,
        };
        written_file.set_modified(modified)?;
        Ok(bytes)
    })();
    drop(written_file);

    let published = copy_result.and_then(|bytes| {
        fs::set_permissions(written_path, permissions)?;
        if let Some(temporary_path) = &temporary_path {
            replace_target_with_staged_copy(temporary_path, target)?;
        }
        Ok(bytes)
    });
    if published.is_err() {
        remove_staging_path(written_path);
    }
    published
}

/// Rename a completed `.copy-tmp` file over `target` using the rollback-safe overwrite path of [`safe_rename`].
fn replace_target_with_staged_copy(temporary_path: &Path, target: &Path) -> io::Result<()> {
    safe_rename(temporary_path, target, OverwritePolicy::Overwrite).map(|_| ())
}

/// Recreate a symbolic link at the target.
#[cfg(unix)]
fn copy_symlink(source: &Path, target: &Path, _visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    let link_target = fs::read_link(source)?;
    if fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(target)?;
    }
    std::os::unix::fs::symlink(link_target, target)
}

/// Copy the target a symbolic link points to, since creating links needs extra privileges on Windows.
#[cfg(not(unix))]
fn copy_symlink(source: &Path, target: &Path, visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    if fs::metadata(source)?.is_dir() {
        let canonical = dunce::canonicalize(source)?;
        if !visited.insert(canonical.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Detected symlink directory cycle at {}", source.display()),
            ));
        }
        let result = copy_dir_contents(source, target, visited);
        visited.remove(&canonical);
        result
    } else {
        copy_file_with_times(source, target).map(|_| ())
    }
}

/// Canonicalize the longest existing prefix of a path and apply the remaining components lexically.
fn canonicalize_existing_prefix(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let components: Vec<Component<'_>> = absolute.components().collect();
    for prefix_len in (1..=components.len()).rev() {
        let prefix: PathBuf = components.get(..prefix_len).unwrap_or_default().iter().collect();
        if let Ok(mut canonical) = dunce::canonicalize(&prefix) {
            for component in components.get(prefix_len..).unwrap_or_default() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        canonical.pop();
                    }
                    other => canonical.push(other.as_os_str()),
                }
            }
            return Ok(canonical);
        }
    }

    let mut normalized = PathBuf::new();
    for component in components {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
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

/// Parent directory used for comparing whether two paths sit in the same directory.
fn parent_dir_for_comparison(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        Some(Path::new("."))
    } else {
        Some(parent)
    }
}

/// Return whether two distinct directory entries in `directory` match `left_name` and `right_name`.
///
/// Matching checks both exact bytes and Unicode-normalized case-folded spellings
/// so that hard links in the same directory are never collapsed on case-insensitive file systems.
fn directory_has_both_entries(directory: &Path, left_name: &std::ffi::OsStr, right_name: &std::ffi::OsStr) -> bool {
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    let left_key = into_nfc(left_name.to_string_lossy().into_owned()).to_lowercase();
    let right_key = into_nfc(right_name.to_string_lossy().into_owned()).to_lowercase();
    let mut matching_entries = 0usize;
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let key = into_nfc(name.to_string_lossy().into_owned()).to_lowercase();
        let matches = name == left_name || name == right_name || key == left_key || key == right_key;
        if matches {
            matching_entries += 1;
            if matching_entries >= 2 {
                return true;
            }
        }
    }
    false
}

/// Compare entry identity without following a final symbolic link.
///
/// Returns `Some((is_directory, link_count))` when both paths name the same underlying object.
#[cfg(unix)]
fn same_entry_metadata_without_following(left: &Path, right: &Path) -> Option<(bool, u64)> {
    use std::os::unix::fs::MetadataExt;

    let left_meta = fs::symlink_metadata(left).ok()?;
    let right_meta = fs::symlink_metadata(right).ok()?;
    if same_unix_file_identity(&left_meta, &right_meta) {
        Some((left_meta.is_dir(), left_meta.nlink()))
    } else {
        None
    }
}

/// Compare entry identity without following a final symbolic link on Windows.
///
/// Returns `Some((is_directory, link_count))` when both paths name the same underlying object.
#[cfg(windows)]
fn same_entry_metadata_without_following(left: &Path, right: &Path) -> Option<(bool, u64)> {
    let (left_id, left_links) = windows_file_identity(left, false)?;
    let (right_id, _) = windows_file_identity(right, false)?;
    if left_id == right_id {
        let is_directory = fs::symlink_metadata(left).ok()?.is_dir();
        Some((is_directory, u64::from(left_links)))
    } else {
        None
    }
}

/// Fallback when neither Unix nor Windows file identity metadata is available.
#[cfg(not(any(unix, windows)))]
const fn same_entry_metadata_without_following(_left: &Path, _right: &Path) -> Option<(bool, u64)> {
    None
}

/// Compare device and inode numbers for two sets of Unix file metadata.
#[cfg(unix)]
fn same_unix_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    left.dev() == right.dev() && left.ino() == right.ino()
}

/// Compare device and inode numbers, following symbolic links.
#[cfg(unix)]
fn paths_refer_to_same_file_by_metadata(left: &Path, right: &Path) -> bool {
    match (fs::metadata(left), fs::metadata(right)) {
        (Ok(left), Ok(right)) => same_unix_file_identity(&left, &right),
        _ => false,
    }
}

/// Compare Windows volume serial number and file index, following symbolic links.
#[cfg(windows)]
fn paths_refer_to_same_file_by_metadata(left: &Path, right: &Path) -> bool {
    let Some((left_id, _)) = windows_file_identity(left, true) else {
        return false;
    };
    let Some((right_id, _)) = windows_file_identity(right, true) else {
        return false;
    };

    left_id == right_id
}

/// Read the Windows volume serial, file index, and link count for `path`.
#[cfg(windows)]
fn windows_file_identity(path: &Path, follow_symlinks: bool) -> Option<((u32, u32, u32), u32)> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let flags = if follow_symlinks {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    };

    // SAFETY: The path buffer is null terminated and lives for the duration of the calls.
    // The handle returned by CreateFileW is closed before returning when it is valid.
    #[expect(unsafe_code, reason = "opening a file handle through the Win32 API")]
    unsafe {
        let handle = CreateFileW(
            path_wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }

        let information = windows_file_information(handle);
        _ = CloseHandle(handle);
        information.ok().filter(|(id, _)| has_valid_windows_file_id(*id))
    }
}

/// Read the Windows file identity and link count from an open handle.
#[cfg(windows)]
fn windows_file_information(handle: std::os::windows::io::RawHandle) -> io::Result<((u32, u32, u32), u32)> {
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

    // SAFETY: Callers keep the handle open for the call, and the output points to a writable structure.
    #[expect(unsafe_code, reason = "reading file information through the Win32 API")]
    let information = unsafe {
        let mut information = std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>();
        if GetFileInformationByHandle(handle, &raw mut information) == 0 {
            return Err(io::Error::last_os_error());
        }
        information
    };
    Ok((
        (
            information.dwVolumeSerialNumber,
            information.nFileIndexHigh,
            information.nFileIndexLow,
        ),
        information.nNumberOfLinks,
    ))
}

/// Fallback when neither Unix nor Windows file identity metadata is available.
#[cfg(not(any(unix, windows)))]
const fn paths_refer_to_same_file_by_metadata(_left: &Path, _right: &Path) -> bool {
    false
}

/// Compare two paths after canonicalizing both of them.
fn paths_refer_to_same_file_by_canonical_path(left: &Path, right: &Path) -> bool {
    match (dunce::canonicalize(left), dunce::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Return whether a Windows `(volume_serial, index_high, index_low)` tuple carries a non-zero file index.
///
/// Some Windows network redirectors
/// and virtual filesystems return a non-zero volume serial number with a zero file index,
/// which must not collapse distinct files into one identity.
#[cfg(any(windows, test))]
const fn has_valid_windows_file_id(id: (u32, u32, u32)) -> bool {
    let (_, index_high, index_low) = id;
    index_high != 0 || index_low != 0
}

/// Compare two Windows `(volume_serial, index_high, index_low)` tuples when both carry usable file indices.
#[cfg(any(windows, test))]
fn same_windows_file_id(left: (u32, u32, u32), right: (u32, u32, u32)) -> bool {
    has_valid_windows_file_id(left) && left == right
}

/// Extract the 48-bit NTFS file reference from a Windows `(volume_serial, index_high, index_low)` tuple.
#[cfg(any(windows, test))]
fn windows_file_reference(id: (u32, u32, u32)) -> Option<u64> {
    if !has_valid_windows_file_id(id) {
        return None;
    }
    let (_, index_high, index_low) = id;
    let reference = ((u64::from(index_high) << 32) | u64::from(index_low)) & FILE_REFERENCE_MASK;
    (reference != 0).then_some(reference)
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
mod test_write_atomically {
    use super::*;

    use tempfile::TempDir;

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
        use std::os::unix::fs::PermissionsExt;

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

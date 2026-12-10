//! File copying, recursive directory copying, and atomic file write helpers.
//!
//! Provides timestamp- and permission-preserving file copying with staged replacement,
//! recursive directory copying with self-copy protection, symlink copying,
//! unique sibling path generation, and atomic file writes.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use crate::append_extension_to_path;

#[cfg(unix)]
use super::identity::same_unix_file_identity;
use super::identity::{canonicalize_existing_prefix, paths_refer_to_same_file};
#[cfg(windows)]
use super::identity::{same_windows_file_id, windows_file_information};
use super::{CopyProgress, OverwritePolicy, progress_copy, remove_staging_path, safe_rename};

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

/// Resolve the destination path of a symlink when canonicalization fails, such as for a dangling link.
pub(super) fn resolve_symlink_target(link_path: &Path) -> io::Result<PathBuf> {
    let raw_target = fs::read_link(link_path)?;
    if raw_target.is_absolute() {
        Ok(raw_target)
    } else {
        Ok(link_path.parent().unwrap_or_else(|| Path::new(".")).join(raw_target))
    }
}

/// Create a brand-new sibling temporary file with `O_EXCL` semantics so concurrent writers cannot collide.
pub(super) fn create_unique_sibling_file(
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

/// Copy one file like [`copy_file_with_times`], reporting the copied bytes to `progress` when provided.
pub(super) fn copy_file_with_times_reporting(
    source: &Path,
    target: &Path,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<u64> {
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

/// Recreate a symbolic link at the target.
#[cfg(unix)]
pub(super) fn copy_symlink(source: &Path, target: &Path, _visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    let link_target = fs::read_link(source)?;
    if fs::symlink_metadata(target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(target)?;
    }
    std::os::unix::fs::symlink(link_target, target)
}

/// Copy the target a symbolic link points to, since creating links needs extra privileges on Windows.
#[cfg(not(unix))]
pub(super) fn copy_symlink(source: &Path, target: &Path, visited: &mut HashSet<PathBuf>) -> io::Result<()> {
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

/// Rename a completed `.copy-tmp` file over `target` using the rollback-safe overwrite path of [`safe_rename`].
pub(super) fn replace_target_with_staged_copy(temporary_path: &Path, target: &Path) -> io::Result<()> {
    safe_rename(temporary_path, target, OverwritePolicy::Overwrite).map(|_| ())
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

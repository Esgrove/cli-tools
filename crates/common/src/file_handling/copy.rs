//! File copying, recursive directory copying, and atomic file write helpers.
//!
//! Provides timestamp- and permission-preserving file copying with staged replacement,
//! recursive directory copying with self-copy protection, symlink copying,
//! unique sibling path generation, and atomic file writes.

use std::collections::HashSet;
use std::ffi::OsString;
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
        // Windows cannot rename over a read-only file, so the flag of the target was cleared above.
        // The target is still the original file here, and it gets the flag back.
        #[cfg(windows)]
        if let Some(permissions) = target_permissions.filter(fs::Permissions::readonly) {
            let _ = fs::set_permissions(&target, permissions);
        }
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

/// Recursively copy a directory into a brand-new `target` directory, failing on any entry collision.
///
/// Unlike [`copy_dir_recursive`], every directory, regular file,
/// and symlink in the copied tree is created exclusively
/// so case-insensitive or concurrent destination collisions abort instead of overwriting data.
/// If copying fails after `target` is created, the partial `target` tree is removed.
///
/// # Errors
/// Returns `InvalidInput` when `target` is `source` or lies inside it.
/// Returns `AlreadyExists` when `target` or any copied entry collides with an existing destination entry.
/// Otherwise returns any I/O error encountered while reading `source` or writing `target`.
pub fn copy_dir_recursive_exclusive(source: &Path, target: &Path) -> io::Result<()> {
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

    fs::create_dir(target)?;
    let mut visited = HashSet::new();
    visited.insert(canonical_source);
    if let Err(error) = copy_dir_contents_exclusive(source, target, &mut visited) {
        let _ = fs::remove_dir_all(target);
        return Err(error);
    }
    Ok(())
}

/// Copy `source` into an exclusively claimed sibling staging directory next to `target`.
///
/// The staging directory is created with `create_dir`, so pre-existing siblings are never overwritten or removed.
/// Every entry inside the staged tree is created exclusively,
/// aborting and removing only the claimed staging directory if any collision or I/O error occurs.
///
/// # Errors
/// Returns `InvalidInput` when the staging directory lies inside `source`.
/// Returns `AlreadyExists` when two entries in `source` collide on the destination filesystem.
/// Otherwise returns any I/O error encountered while reading `source` or writing the staging tree.
pub fn stage_dir_copy(source: &Path, target: &Path, extension: &str) -> io::Result<PathBuf> {
    let canonical_source = dunce::canonicalize(source)?;
    let staging_dir = create_unique_sibling_directory(target, extension)?;
    let canonical_staging = canonicalize_existing_prefix(&staging_dir)?;
    if canonical_staging.starts_with(&canonical_source) {
        let _ = fs::remove_dir(&staging_dir);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Cannot copy directory {} into itself at {}",
                source.display(),
                staging_dir.display()
            ),
        ));
    }

    let mut visited = HashSet::new();
    visited.insert(canonical_source);
    if let Err(error) = copy_dir_contents_exclusive(source, &staging_dir, &mut visited) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }
    Ok(staging_dir)
}

/// Create a brand-new hidden sibling directory next to `target` without colliding with existing entries.
///
/// # Errors
/// Returns `InvalidInput` if `target` has no file name, or any I/O error from directory creation.
pub fn create_unique_sibling_directory(target: &Path, extension: &str) -> io::Result<PathBuf> {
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
    create_unique_file(
        |counter| {
            if counter == 0 {
                append_extension_to_path(target, extension)
            } else {
                append_extension_to_path(target, format!("{counter}.{extension}"))
            }
        },
        target_permissions,
    )
}

/// Create a brand-new file at the first path of `candidate_path` that is free, counting up from zero.
///
/// The file is as restrictive as `permissions` on Unix, and has the mode of any new file without them.
pub(super) fn create_unique_file(
    candidate_path: impl Fn(u32) -> PathBuf,
    permissions: Option<&fs::Permissions>,
) -> io::Result<(fs::File, PathBuf)> {
    let mut counter: u32 = 0;
    loop {
        let candidate = candidate_path(counter);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(permissions) = permissions {
            // Ensure the file starts at least as restrictive as the target while remaining writable during staging.
            options.mode(permissions.mode() | 0o200);
        }
        #[cfg(not(unix))]
        let _ = permissions;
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
    copy_file_with_times_inner(source, target, progress, false).map(|(bytes, _)| bytes)
}

/// Copy one regular file for a copy-based move and return the verified identity of the opened source.
///
/// Fails if the opened source file changes in place while being copied.
pub(super) fn copy_file_for_move(
    source: &Path,
    target: &Path,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<super::RegularFileIdentity> {
    let (_, identity) = copy_file_with_times_inner(source, target, progress, true)?;
    identity.ok_or_else(|| io::Error::other("Missing source identity after move copy"))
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

/// Copy directory contents into an already created `target`, failing on any entry collision.
pub(super) fn copy_dir_contents_exclusive(
    source: &Path,
    target: &Path,
    visited: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            fs::create_dir(&target_path)?;
            copy_dir_contents_exclusive(&source_path, &target_path, visited)?;
        } else if file_type.is_symlink() {
            copy_symlink_exclusive(&source_path, &target_path, visited)?;
        } else if file_type.is_file() {
            copy_file_exclusive(&source_path, &target_path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Cannot copy special file: {}", source_path.display()),
            ));
        }
    }

    Ok(())
}

/// Copy one file to `target` with timestamps and permissions, optionally binding the copy to its open source identity.
fn copy_file_with_times_inner(
    source: &Path,
    target: &Path,
    progress: Option<CopyProgress<'_>>,
    verify_source_unchanged: bool,
) -> io::Result<(u64, Option<super::RegularFileIdentity>)> {
    let mut source_file = fs::File::open(source)?;
    let source_identity = if verify_source_unchanged {
        Some(super::RegularFileIdentity::from_open_file(&source_file)?)
    } else {
        None
    };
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
        if let Some(expected_identity) = source_identity
            && super::RegularFileIdentity::from_open_file(&source_file)? != expected_identity
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Source file changed while copying: {}", source.display()),
            ));
        }
        written_file.set_modified(modified)?;
        Ok(bytes)
    })();
    drop(written_file);

    let published = copy_result.and_then(|bytes| {
        fs::set_permissions(written_path, permissions)?;
        if let Some(temporary_path) = &temporary_path {
            replace_target_with_staged_copy(temporary_path, target)?;
        }
        Ok((bytes, source_identity))
    });
    if published.is_err() {
        remove_staging_path(written_path);
    }
    published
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

/// Copy one file into a brand-new `target`, failing with `AlreadyExists` instead of overwriting.
fn copy_file_exclusive(source: &Path, target: &Path) -> io::Result<u64> {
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

    let mut target_file = fs::OpenOptions::new().write(true).create_new(true).open(target)?;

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

    let copy_result = (|| -> io::Result<u64> {
        let bytes = io::copy(&mut source_file, &mut target_file)?;
        target_file.set_modified(modified)?;
        Ok(bytes)
    })();
    drop(target_file);

    let published = copy_result.and_then(|bytes| {
        fs::set_permissions(target, permissions)?;
        Ok(bytes)
    });
    if published.is_err() {
        remove_staging_path(target);
    }
    published
}

/// Recreate a symbolic link at `target` without replacing any existing entry.
#[cfg(unix)]
fn copy_symlink_exclusive(source: &Path, target: &Path, _visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    let link_target = fs::read_link(source)?;
    std::os::unix::fs::symlink(link_target, target)
}

/// Copy a symbolic link target on non-Unix platforms without overwriting any existing entry.
#[cfg(not(unix))]
fn copy_symlink_exclusive(source: &Path, target: &Path, visited: &mut HashSet<PathBuf>) -> io::Result<()> {
    if fs::metadata(source)?.is_dir() {
        let canonical = dunce::canonicalize(source)?;
        if !visited.insert(canonical.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Detected symlink directory cycle at {}", source.display()),
            ));
        }
        fs::create_dir(target)?;
        let result = copy_dir_contents_exclusive(source, target, visited);
        visited.remove(&canonical);
        result
    } else {
        copy_file_exclusive(source, target).map(|_| ())
    }
}

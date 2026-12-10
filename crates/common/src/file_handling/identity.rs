//! File identity, case sensitivity, and platform-specific metadata helpers.
//!
//! Provides same-file and same-entry detection without following final symlinks,
//! case-only rename detection, directory case-sensitivity probing,
//! and NTFS file reference extraction on Windows.

use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
};

use crate::into_nfc;

/// Mask of the 48-bit MFT record number in an NTFS file reference, without the 16-bit sequence number.
#[cfg(any(windows, test))]
const FILE_REFERENCE_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Platform file identity and change metadata of a regular file, captured without following symlinks.
///
/// Distinguishes a file replaced by a directory, symbolic link,
/// different regular file with identical size and modification time, or modified in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegularFileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    file_index_high: u32,
    #[cfg(windows)]
    file_index_low: u32,
    size: u64,
    modified: SystemTime,
}

impl RegularFileIdentity {
    /// Capture the identity and change metadata of a regular file without following a final symbolic link.
    ///
    /// # Errors
    /// Returns `InvalidInput` if `path` is not a regular file,
    /// `Unsupported` if platform file identity cannot be verified,
    /// or any I/O error from reading metadata or file handles.
    pub fn capture(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Path is not a regular file: {}", path.display()),
            ));
        }
        let size = metadata.len();
        let modified = metadata.modified()?;

        #[cfg(unix)]
        {
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                size,
                modified,
            })
        }

        #[cfg(windows)]
        {
            let Some(((volume_serial, file_index_high, file_index_low), _)) = windows_file_identity(path, false) else {
                return Err(io::Error::other(format!(
                    "Could not establish Windows file identity for {}",
                    path.display()
                )));
            };
            Ok(Self {
                volume_serial,
                file_index_high,
                file_index_low,
                size,
                modified,
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (size, modified);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Regular file identity verification is not supported on this platform",
            ))
        }
    }

    /// Capture the identity and change metadata of an already-open regular file handle.
    ///
    /// # Errors
    /// Returns `InvalidInput` if `file` is not a regular file,
    /// `Unsupported` if platform file identity cannot be verified,
    /// or any I/O error from reading metadata or handle information.
    pub fn from_open_file(file: &fs::File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Open handle is not a regular file",
            ));
        }
        let size = metadata.len();
        let modified = metadata.modified()?;

        #[cfg(unix)]
        {
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                size,
                modified,
            })
        }

        #[cfg(windows)]
        {
            let (id, _) = windows_file_information(file.as_raw_handle())?;
            if !has_valid_windows_file_id(id) {
                return Err(io::Error::other(
                    "Could not establish Windows file identity for open file",
                ));
            }
            let (volume_serial, file_index_high, file_index_low) = id;
            Ok(Self {
                volume_serial,
                file_index_high,
                file_index_low,
                size,
                modified,
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (size, modified);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Regular file identity verification is not supported on this platform",
            ))
        }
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

/// Canonicalize the longest existing prefix of a path and apply the remaining components lexically.
pub(super) fn canonicalize_existing_prefix(path: &Path) -> io::Result<PathBuf> {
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

/// Compare entry identity without following a final symbolic link.
///
/// Returns `Some((is_directory, link_count))` when both paths name the same underlying object.
#[cfg(unix)]
pub(super) fn same_entry_metadata_without_following(left: &Path, right: &Path) -> Option<(bool, u64)> {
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
pub(super) fn same_entry_metadata_without_following(left: &Path, right: &Path) -> Option<(bool, u64)> {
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
pub(super) const fn same_entry_metadata_without_following(_left: &Path, _right: &Path) -> Option<(bool, u64)> {
    None
}

/// Compare device and inode numbers for two sets of Unix file metadata.
#[cfg(unix)]
pub(super) fn same_unix_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

/// Read the Windows file identity and link count from an open handle.
#[cfg(windows)]
pub(super) fn windows_file_information(handle: std::os::windows::io::RawHandle) -> io::Result<((u32, u32, u32), u32)> {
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

/// Return whether a Windows `(volume_serial, index_high, index_low)` tuple carries a non-zero file index.
///
/// Some Windows network redirectors
/// and virtual filesystems return a non-zero volume serial number with a zero file index,
/// which must not collapse distinct files into one identity.
#[cfg(any(windows, test))]
pub(super) const fn has_valid_windows_file_id(id: (u32, u32, u32)) -> bool {
    let (_, index_high, index_low) = id;
    index_high != 0 || index_low != 0
}

/// Compare two Windows `(volume_serial, index_high, index_low)` tuples when both carry usable file indices.
#[cfg(any(windows, test))]
pub(super) fn same_windows_file_id(left: (u32, u32, u32), right: (u32, u32, u32)) -> bool {
    has_valid_windows_file_id(left) && left == right
}

/// Extract the 48-bit NTFS file reference from a Windows `(volume_serial, index_high, index_low)` tuple.
#[cfg(any(windows, test))]
pub(super) fn windows_file_reference(id: (u32, u32, u32)) -> Option<u64> {
    if !has_valid_windows_file_id(id) {
        return None;
    }
    let (_, index_high, index_low) = id;
    let reference = ((u64::from(index_high) << 32) | u64::from(index_low)) & FILE_REFERENCE_MASK;
    (reference != 0).then_some(reference)
}

/// Compare two paths after canonicalizing both of them.
pub(super) fn paths_refer_to_same_file_by_canonical_path(left: &Path, right: &Path) -> bool {
    match (dunce::canonicalize(left), dunce::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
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

/// Fallback when neither Unix nor Windows file identity metadata is available.
#[cfg(not(any(unix, windows)))]
const fn paths_refer_to_same_file_by_metadata(_left: &Path, _right: &Path) -> bool {
    false
}

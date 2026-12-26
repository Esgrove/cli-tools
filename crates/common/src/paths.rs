//! Path resolution, normalization, filtering, unique naming, and trash helpers.
//!
//! Provides input and output path resolution, Unicode NFC name normalization,
//! hidden and system directory checks, unique destination path generation,
//! and system trash or direct deletion for local and network paths.

use std::env;
use std::ffi::{OsStr, OsString};
#[cfg(windows)]
use std::path::{Component, Prefix};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(target_os = "macos")]
use trash::macos::{DeleteMethod, TrashContextExtMacos};
use unicode_normalization::UnicodeNormalization;

use crate::{TargetReservations, is_network_path, os_str_to_string, path_to_string};

/// System directories that should be skipped when iterating files.
const SYSTEM_DIRECTORIES: &[&str] = &[
    // Windows
    "$RECYCLE.BIN",
    "System Volume Information",
    // macOS
    ".Spotlight-V100",
    ".fseventsd",
    ".Trashes",
    // Linux
    "lost+found",
    // NAS
    "#Recycle",
    // Serato DJ library metadata
    "_Serato_",
];

/// A file name split into its stem and its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileNameParts<'a> {
    /// The name without its extension and the dot before it.
    pub stem: &'a OsStr,
    /// The extension without its dot, or `None` when the name has none.
    pub extension: Option<&'a OsStr>,
}

/// Append an extension to `PathBuf`, stripping any trailing path separators first.
#[must_use]
pub fn append_extension_to_path(path: &Path, extension: impl AsRef<OsStr>) -> PathBuf {
    let normalized: PathBuf = if path.as_os_str().is_empty() {
        PathBuf::new()
    } else {
        path.components().collect()
    };
    let mut os_string: OsString = normalized.into();
    os_string.push(".");
    os_string.push(extension);
    os_string.into()
}

/// Split the file name of a path at its last dot, or return `None` when the path has no file name.
///
/// Text with whitespace after the last dot is part of the name,
/// so "Dr. Strangelove 1964" has no extension.
#[must_use]
pub fn split_file_name(path: &Path) -> Option<FileNameParts<'_>> {
    let extension = path
        .extension()
        .filter(|extension| !extension.to_string_lossy().contains(char::is_whitespace));
    let stem = if extension.is_some() {
        path.file_stem()
    } else {
        path.file_name()
    }?;
    Some(FileNameParts { stem, extension })
}

/// Get filename from Path with special characters retained instead of decomposed.
///
/// The name is split as in [`split_file_name`].
///
/// # Errors
/// Returns an error if the file stem cannot be extracted from the path.
pub fn get_normalized_file_name_and_extension(path: &Path) -> Result<(String, String)> {
    let FileNameParts { stem, extension } = split_file_name(path).context("Failed to get file stem")?;
    let file_stem = os_str_to_string(stem);
    let file_extension = os_str_to_string(extension.unwrap_or_default());

    // Rust uses Unicode NFD (Normalization Form Decomposed) by default,
    // which converts special chars like "å" to "a\u{30a}",
    // which then get printed as a regular "a".
    // Use NFC (Normalization Form Composed)
    // from unicode_normalization crate to retain the correct format and not cause issues later on.
    // https://github.com/unicode-rs/unicode-normalization

    Ok((into_nfc(file_stem), into_nfc(file_extension)))
}

/// Get the normalized directory name from a Path with special characters retained.
///
/// # Errors
/// Returns an error if the directory name cannot be extracted from the path.
pub fn get_normalized_dir_name(path: &Path) -> Result<String> {
    let dir_name = os_str_to_string(path.file_name().context("Failed to get directory name")?);

    Ok(into_nfc(dir_name))
}

/// Check if entry is a hidden file or directory (starts with '.')
#[must_use]
pub fn is_hidden(entry: &walkdir::DirEntry) -> bool {
    let name_bytes = entry.file_name().as_encoded_bytes();
    name_bytes.first() == Some(&b'.')
}

/// Check if entry is a hidden file or directory (starts with '.')
#[cfg(feature = "async")]
#[must_use]
pub fn is_hidden_tokio(entry: &tokio::fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name_bytes = name.as_encoded_bytes();
    name_bytes.first() == Some(&b'.')
}

/// Check if a path is a hidden file or directory (name starts with '.')
#[must_use]
pub fn is_hidden_path(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().first() == Some(&b'.'))
}

/// Check if entry is a system directory that should be skipped.
/// Returns true for OS-specific directories like `$RECYCLE.BIN`, `.Spotlight-V100`, or `lost+found`.
#[must_use]
pub fn is_system_directory(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    SYSTEM_DIRECTORIES.iter().any(|dir| name.eq_ignore_ascii_case(dir))
}

/// Check if entry is a system directory that should be skipped.
/// Returns true for OS-specific directories like `$RECYCLE.BIN`, `.Spotlight-V100`, or `lost+found`.
#[cfg(feature = "async")]
#[must_use]
pub fn is_system_directory_tokio(entry: &tokio::fs::DirEntry) -> bool {
    if !entry.path().is_dir() {
        return false;
    }
    let file_name = entry.file_name();
    let name = file_name.to_string_lossy();
    SYSTEM_DIRECTORIES.iter().any(|dir| name.eq_ignore_ascii_case(dir))
}

/// Check if a path is a system directory that should be skipped.
/// Returns true for OS-specific directories like `$RECYCLE.BIN`, `.Spotlight-V100`, or `lost+found`.
#[must_use]
pub fn is_system_directory_path(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        SYSTEM_DIRECTORIES.iter().any(|dir| name.eq_ignore_ascii_case(dir))
    })
}

/// Check if entry should be skipped (hidden or system directory).
/// Combines `is_hidden` and `is_system_directory` checks.
/// The walk root itself is never skipped, since the user asked for it explicitly.
#[must_use]
pub fn should_skip_entry(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0 && (is_hidden(entry) || is_system_directory(entry))
}

/// Check if a path should be skipped (hidden or system directory).
/// Combines `is_hidden_path` and `is_system_directory_path` checks,
/// for walkers that do not hand out a [`walkdir::DirEntry`].
#[must_use]
pub fn should_skip_path(path: &Path) -> bool {
    is_hidden_path(path) || is_system_directory_path(path)
}

/// Check if directory is empty (contains no files or subdirectories).
///
/// Returns `false` when the path does not exist, is not a directory, or cannot be read.
#[must_use]
pub fn is_directory_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

/// Insert a suffix before the file extension.
///
/// Takes a path and inserts the given suffix string between the file stem and the file extension.
/// If the file has no extension, the suffix is appended to the end.
///
/// ```rust
/// use std::path::Path;
/// use cli_tools_common::insert_suffix_before_extension;
///
/// // Basic usage with extension
/// let path = Path::new("video.1080p.mp4");
/// let result = insert_suffix_before_extension(path, ".x265");
/// assert_eq!(result.to_str().unwrap(), "video.1080p.x265.mp4");
///
/// // With directory path
/// let path = Path::new("subdir/video.mp4");
/// let result = insert_suffix_before_extension(path, ".converted");
/// assert_eq!(result, Path::new("subdir/video.converted.mp4"));
///
/// // Without extension
/// let path = Path::new("README");
/// let result = insert_suffix_before_extension(path, ".backup");
/// assert_eq!(result.to_str().unwrap(), "README.backup");
/// ```
#[must_use]
pub fn insert_suffix_before_extension(path: &Path, suffix: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let mut new_name = path.file_stem().map_or_default(OsStr::to_os_string);
    new_name.push(suffix);
    if let Some(extension) = path.extension()
        && !extension.is_empty()
    {
        new_name.push(".");
        new_name.push(extension);
    }

    if parent.as_os_str().is_empty() {
        PathBuf::from(new_name)
    } else {
        parent.join(new_name)
    }
}

/// Resolves the provided input path to a directory or file to an absolute path.
///
/// If `path` is `None`, the current working directory is used.
/// The function verifies that the provided path exists and is accessible,
/// returning an error if it does not.
/// ```rust
/// use std::path::Path;
/// use cli_tools_common::resolve_input_path;
///
/// let path = Path::new("src");
/// let absolute_path = resolve_input_path(Some(path)).unwrap();
/// ```
/// # Errors
/// Returns an error if:
/// - The current working directory cannot be determined
/// - The provided path does not exist or is not accessible
/// - Path canonicalization fails
#[inline]
pub fn resolve_input_path(path: Option<&Path>) -> Result<PathBuf> {
    match path.map(trim_path) {
        Some(input_path) if !input_path.as_os_str().is_empty() => resolve_existing_path(&input_path),
        _ => resolve_existing_path(&env::current_dir().context("Failed to get current working directory")?),
    }
}

/// Resolve an input path for rename operations without following a final symbolic link.
///
/// If `path` is `None` or empty, the current working directory is resolved.
/// For a non-symlink entry, behaves identically to [`resolve_input_path`].
/// For a final symbolic link (including a dangling link),
/// canonicalizes the parent directory while preserving the link's own filename so callers rename
/// or reject the link entry itself instead of mutating its referent.
///
/// # Errors
/// Returns an error if the current working directory cannot be determined,
/// the entry does not exist, or parent directory canonicalization fails.
pub fn resolve_input_path_preserving_symlink(path: Option<&Path>) -> Result<PathBuf> {
    let Some(raw_path) = path else {
        return resolve_existing_path(&env::current_dir().context("Failed to get current working directory")?);
    };
    let input_path = trim_path_preserving_symlink(raw_path);
    if input_path.as_os_str().is_empty() {
        return resolve_existing_path(&env::current_dir().context("Failed to get current working directory")?);
    }

    let metadata = std::fs::symlink_metadata(&input_path).map_err(|_| {
        anyhow::anyhow!(
            "Input path does not exist or is not accessible: '{}'",
            input_path.display()
        )
    })?;
    if !metadata.file_type().is_symlink() {
        return resolve_existing_path(&input_path);
    }

    let absolute = if input_path.is_absolute() {
        input_path
    } else {
        env::current_dir()
            .context("Failed to get current working directory")?
            .join(input_path)
    };
    let Some(file_name) = absolute.file_name().map(OsStr::to_os_string) else {
        return Ok(absolute);
    };
    let parent = absolute
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(
            || env::current_dir().context("Failed to get current working directory"),
            |parent| Ok(parent.to_path_buf()),
        )?;
    let resolved_parent = resolve_existing_path(&parent)?;
    Ok(resolved_parent.join(file_name))
}

/// Resolves the provided input path to a directory or file to an absolute path.
///
/// If `path` is `None` or an empty string, the current working directory is used.
/// The function verifies that the provided path exists and is accessible,
/// returning an error if it does not.
///
/// ```rust
/// use std::path::PathBuf;
/// use cli_tools_common::resolve_input_path_str;
///
/// let path = Some("src");
/// let absolute_path = resolve_input_path_str(path).unwrap();
/// ```
/// # Errors
/// Returns an error if:
/// - The current working directory cannot be determined
/// - The provided path does not exist or is not accessible
/// - Path canonicalization fails
#[inline]
pub fn resolve_input_path_str(path: Option<&str>) -> Result<PathBuf> {
    resolve_input_path(path.map(Path::new))
}

/// Resolves a required input path to an absolute path.
///
/// Unlike `resolve_input_path`,
/// this function does not fall back to the current working directory when the path is empty.
/// It requires a valid, non-empty path.
/// ```rust
/// use std::path::Path;
/// use cli_tools_common::resolve_required_input_path;
///
/// let path = Path::new("src");
/// let absolute_path = resolve_required_input_path(path).unwrap();
/// ```
/// # Errors
/// Returns an error if:
/// - The provided path is empty
/// - The path does not exist or is not accessible
/// - Path canonicalization fails
pub fn resolve_required_input_path(path: &Path) -> Result<PathBuf> {
    let input_path = trim_path(path);

    if input_path.as_os_str().is_empty() {
        anyhow::bail!("Input path cannot be empty");
    }

    resolve_existing_path(&input_path)
}

/// Resolves a required input path to an absolute path.
///
/// Unlike `resolve_input_path`,
/// this function does not fall back to the current working directory when the path is empty.
/// It requires a valid, non-empty path.
/// ```rust
/// use cli_tools_common::resolve_required_input_path_str;
///
/// let path = "src";
/// let absolute_path = resolve_required_input_path_str(path).unwrap();
/// ```
/// # Errors
/// Returns an error if:
/// - The provided path is empty
/// - The path does not exist or is not accessible
/// - Path canonicalization fails
pub fn resolve_required_input_path_str(path: &str) -> Result<PathBuf> {
    resolve_required_input_path(Path::new(path))
}

/// Resolves the provided output path relative to an absolute input path.
///
/// If `path` is provided, it is used directly.
/// If `path` is `None` or an empty string, and the absolute input path is a file,
/// the parent directory of the input path is used.
/// Otherwise, the input directory is used as the output path.
/// # Errors
/// Returns an error if the parent directory cannot be determined when the input path is a file.
#[inline]
pub fn resolve_output_path(path: Option<&str>, absolute_input_path: &Path) -> Result<PathBuf> {
    let output_path = {
        let path = path.unwrap_or_default().trim().to_string();
        if path.is_empty() {
            if absolute_input_path.is_file() {
                absolute_input_path
                    .parent()
                    .context("Failed to get parent directory")?
                    .to_path_buf()
            } else {
                absolute_input_path.to_path_buf()
            }
        } else {
            dunce::simplified(Path::new(&path)).to_path_buf()
        }
    };
    Ok(dunce::simplified(&output_path).to_path_buf())
}

/// Get a unique file path, adding a counter suffix if the file already exists.
///
/// Given a directory and filename components,
/// this function returns a path that doesn't conflict with existing files.
/// If the initial path exists,
/// it appends an incrementing counter (`.1`, `.2`, etc.) before the extension until a unique path is found.
///
/// # Arguments
///
/// * `dir` - The directory where the file will be placed
/// * `filename` - The complete filename including extension (e.g., "document.txt")
/// * `stem` - The filename without extension (e.g., "document")
/// * `extension` - The file extension without the leading dot (e.g., "txt"), or empty string if none
///
/// # Returns
///
/// A `PathBuf` that is guaranteed not to exist at the time of the call.
///
/// # Example
///
/// ```
/// use std::path::Path;
/// use cli_tools_common::get_unique_path;
///
/// let dir = Path::new("/tmp/output");
/// let filename = "report.pdf";
/// let stem = "report";
/// let extension = "pdf";
///
/// // If "report.pdf" exists, returns "report.1.pdf"
/// // If "report.1.pdf" also exists, returns "report.2.pdf", etc.
/// let unique_path = get_unique_path(dir, filename, stem, extension);
/// ```
#[must_use]
pub fn get_unique_path(dir: &Path, filename: &str, stem: &str, extension: &str) -> PathBuf {
    get_unique_path_with_reservations(dir, filename, stem, extension, &TargetReservations::new())
}

/// Find a numbered destination that is free on disk and not already claimed in this batch.
#[must_use]
pub fn get_unique_path_with_reservations(
    dir: &Path,
    filename: &str,
    stem: &str,
    extension: &str,
    reservations: &TargetReservations,
) -> PathBuf {
    get_unique_path_with_reservations_from(dir, filename, stem, extension, 1, reservations)
}

/// Find a numbered destination starting at `start_index` that is free on disk and not claimed in `reservations`.
#[must_use]
pub fn get_unique_path_with_reservations_from(
    dir: &Path,
    filename: &str,
    stem: &str,
    extension: &str,
    start_index: u32,
    reservations: &TargetReservations,
) -> PathBuf {
    let mut path = dir.join(filename);
    let mut counter = start_index;
    while std::fs::symlink_metadata(&path).is_ok() || reservations.contains(&path) {
        let new_name = if extension.is_empty() {
            format!("{stem}.{counter}")
        } else {
            format!("{stem}.{counter}.{extension}")
        };
        path = dir.join(new_name);
        let Some(next) = counter.checked_add(1) else {
            break;
        };
        counter = next;
    }

    path
}

/// Move a file or directory to the system trash.
///
/// On macOS, uses `NSFileManager` directly instead of scripting Finder,
/// so trashing does not play Finder sounds, require Automation permission,
/// or leave `.DS_Store` files in the parent directory.
///
/// # Errors
/// Returns an error if the path cannot be moved to the system trash.
pub fn move_to_trash(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let context = {
        let mut context = trash::TrashContext::new();
        context.set_delete_method(DeleteMethod::NsFileManager);
        context
    };
    #[cfg(not(target_os = "macos"))]
    let context = trash::TrashContext::new();

    context.delete(path).map_err(std::io::Error::other)
}

/// Delete a file or directory, moving it to the system trash when possible.
///
/// For Windows network paths, uses direct deletion since trash does not work there.
/// For local paths, moves the path to the system trash.
///
/// # Errors
/// Returns an error if the path cannot be deleted or trashed.
pub fn trash_or_delete(path: &Path) -> std::io::Result<()> {
    trash_or_delete_with(path, move_to_trash)
}

/// Delete a regular file, moving it to the system trash when possible.
///
/// Never follows a final symbolic link and never deletes a directory.
/// On network paths, removes only a regular file with `remove_file`.
///
/// # Errors
/// Returns `InvalidInput` if `path` is not a regular file,
/// or any I/O error from metadata lookup, deletion, or trashing.
pub fn trash_or_delete_file(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to delete non-regular file: {}", path.display()),
        ));
    }
    if is_network_path(path) {
        std::fs::remove_file(path)
    } else {
        move_to_trash(path)
    }
}

/// The text in Unicode NFC, returned as is when it already is, which every ASCII name is.
///
/// macOS file systems can return names in the decomposed NFD form,
/// so names read from disk compare and print consistently only after this.
#[must_use]
pub fn into_nfc(text: String) -> String {
    if text.is_ascii() || unicode_normalization::is_nfc_quick(text.chars()) == unicode_normalization::IsNormalized::Yes
    {
        text
    } else {
        text.nfc().collect()
    }
}

/// Return `path` without the Windows verbatim prefix, so `\\?\C:\Media` becomes `C:\Media`
/// and `\\?\UNC\server\share\Media` becomes `\\server\share\Media`.
///
/// Canonicalizing keeps the verbatim form for a path longer than 260 characters or with a reserved name,
/// which makes it compare unequal to the plain spelling of the same path and of its ancestors.
/// The result is for comparing and for keys. A long path may need its verbatim form to be opened.
/// Every other path is returned as is, and so is every path on other platforms.
#[cfg(windows)]
#[must_use]
pub fn without_verbatim_prefix(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut plain = match prefix.kind() {
        Prefix::VerbatimDisk(drive_letter) => OsString::from(format!("{}:", char::from(drive_letter))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc_root = OsString::from(r"\\");
            unc_root.push(server);
            unc_root.push(r"\");
            unc_root.push(share);
            unc_root
        }
        _ => return path.to_path_buf(),
    };
    plain.push(components.as_path());
    PathBuf::from(plain)
}

/// Return `path` without the Windows verbatim prefix, which no path has on this platform.
#[cfg(not(windows))]
#[must_use]
pub fn without_verbatim_prefix(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Return the Windows verbatim form of an absolute `path`, so `C:\Media\Show ` becomes `\\?\C:\Media\Show `
/// and `\\server\share\Media` becomes `\\?\UNC\server\share\Media`.
///
/// Windows opens a verbatim path exactly as spelled.
/// Every other form goes through a normalization that trims trailing spaces and dots from each name,
/// which turns a name that ends in one into the name of a sibling.
/// A path that is not absolute, has a ".." component, or already is verbatim is returned as is,
/// and so is every path on other platforms.
#[cfg(windows)]
#[must_use]
pub fn with_verbatim_prefix(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut verbatim = match prefix.kind() {
        Prefix::Disk(drive_letter) => OsString::from(format!(r"\\?\{}:", char::from(drive_letter))),
        Prefix::UNC(server, share) => {
            let mut unc_root = OsString::from(r"\\?\UNC\");
            unc_root.push(server);
            unc_root.push(r"\");
            unc_root.push(share);
            unc_root
        }
        _ => return path.to_path_buf(),
    };
    if components.next() != Some(Component::RootDir) {
        return path.to_path_buf();
    }
    let mut has_names = false;
    for component in components {
        let Component::Normal(name) = component else {
            return path.to_path_buf();
        };
        verbatim.push(r"\");
        verbatim.push(name);
        has_names = true;
    }
    if !has_names {
        verbatim.push(r"\");
    }
    PathBuf::from(verbatim)
}

/// Return the Windows verbatim form of `path`, which no path has on this platform.
#[cfg(not(windows))]
#[must_use]
pub fn with_verbatim_prefix(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Whether a name in `path` ends in a space or a dot, which Windows trims unless the path is verbatim.
///
/// Such a path opens the entry without the trailing characters there, which is another file when both exist.
/// The "." and ".." components are not names.
#[must_use]
pub fn has_name_windows_trims(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(component, std::path::Component::Normal(name) if name.to_string_lossy().ends_with([' ', '.']))
    })
}

/// Delete a network path, or hand a local path to `move_to_trash`.
///
/// The operation is a parameter, so tests never fill the trash of the user.
///
/// # Errors
/// Returns an error if the path cannot be deleted or trashed.
pub fn trash_or_delete_with(
    path: &Path,
    move_to_trash: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if is_network_path(path) {
        if std::fs::symlink_metadata(path)?.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        }
    } else {
        move_to_trash(path)
    }
}

/// Trim surrounding whitespace from a UTF-8 path unless the literal path already exists on disk.
///
/// Existing paths with leading or trailing spaces are kept intact,
/// and paths that are not valid UTF-8 are returned unchanged.
fn trim_path(path: &Path) -> PathBuf {
    if !path.as_os_str().is_empty() && path.exists() {
        return path.to_path_buf();
    }
    path.to_str()
        .map_or_else(|| path.to_path_buf(), |text| PathBuf::from(text.trim()))
}

/// Trim surrounding whitespace unless the literal path (including a dangling symlink) already exists on disk.
fn trim_path_preserving_symlink(path: &Path) -> PathBuf {
    if !path.as_os_str().is_empty() && std::fs::symlink_metadata(path).is_ok() {
        return path.to_path_buf();
    }
    path.to_str()
        .map_or_else(|| path.to_path_buf(), |text| PathBuf::from(text.trim()))
}

/// Check that a path exists and return its absolute form.
fn resolve_existing_path(filepath: &Path) -> Result<PathBuf> {
    if !filepath.exists() {
        anyhow::bail!(
            "Input path does not exist or is not accessible: '{}'",
            filepath.display()
        );
    }

    let absolute_input_path = dunce::canonicalize(filepath)?;

    // On Windows a path on a mapped network drive canonicalizes to the verbatim path of its share.
    // The drive path is kept instead, made absolute without touching the file system,
    // which gives one spelling however the path was typed: backslashes, no "." or "..", upper case drive letter.
    if path_to_string(&absolute_input_path).starts_with(r"\\?") && !path_to_string(filepath).starts_with(r"\\?") {
        let absolute = std::path::absolute(filepath)
            .with_context(|| format!("Failed to make the path absolute: '{}'", filepath.display()))?;
        #[cfg(windows)]
        let absolute = with_uppercase_drive_letter(&absolute);
        Ok(absolute)
    } else {
        Ok(absolute_input_path)
    }
}

/// Return `path` with its drive letter in upper case, the way canonical paths spell it.
///
/// Two spellings of one drive are equal as paths and different as text,
/// which matters for a path that becomes a database key.
/// A path without a plain drive letter prefix is returned as is.
#[cfg(windows)]
fn with_uppercase_drive_letter(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let Prefix::Disk(drive_letter) = prefix.kind() else {
        return path.to_path_buf();
    };
    let mut spelled = OsString::from(format!("{}:", char::from(drive_letter.to_ascii_uppercase())));
    spelled.push(components.as_path());
    PathBuf::from(spelled)
}

#[cfg(test)]
mod test_windows_path_forms {
    use super::*;

    #[test]
    fn keeps_plain_and_relative_paths() {
        for path in ["relative/file.txt", "/rooted/file.txt", "file.txt", ""] {
            assert_eq!(without_verbatim_prefix(Path::new(path)), PathBuf::from(path));
        }
    }

    #[test]
    #[cfg(windows)]
    fn strips_the_verbatim_drive_and_share_prefixes() {
        let cases = [
            (r"\\?\C:\Media\Show", r"C:\Media\Show"),
            (r"\\?\c:\Media", r"c:\Media"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\C:", r"C:"),
            (r"\\?\UNC\server\share\Media\Show", r"\\server\share\Media\Show"),
            (r"\\?\UNC\server\share", r"\\server\share"),
            (r"C:\Media\Show", r"C:\Media\Show"),
            (r"\\server\share\Media", r"\\server\share\Media"),
            (r"\\.\pipe\filefind", r"\\.\pipe\filefind"),
            (
                r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\Media",
                r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\Media",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                without_verbatim_prefix(Path::new(input)),
                PathBuf::from(expected),
                "{input}"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn adds_the_verbatim_prefix_to_absolute_drive_and_share_paths() {
        let cases = [
            (r"C:\Media\Show ", r"\\?\C:\Media\Show "),
            (r"c:/Media/Show./file.txt.", r"\\?\c:\Media\Show.\file.txt."),
            (r"C:\", r"\\?\C:\"),
            (r"\\server\share\Media\Show ", r"\\?\UNC\server\share\Media\Show "),
            (r"\\server\share", r"\\?\UNC\server\share\"),
            (r"\\?\C:\Media\Show ", r"\\?\C:\Media\Show "),
            (r"C:Media\Show", r"C:Media\Show"),
            (r"C:", r"C:"),
            (r"\Media\Show", r"\Media\Show"),
            (r"Media\Show", r"Media\Show"),
            (r"C:\Media\..\Show", r"C:\Media\..\Show"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(
                with_verbatim_prefix(Path::new(input)),
                PathBuf::from(expected),
                "{input}"
            );
        }
        for input in [r"C:\Media\Show ", r"\\server\share\Media\Show.", r"C:\"] {
            let verbatim = with_verbatim_prefix(Path::new(input));
            assert_eq!(without_verbatim_prefix(&verbatim), PathBuf::from(input), "{input}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_verbatim_path_reaches_the_name_with_a_trailing_space() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("report");
        let spaced = directory.path().join("report ");
        std::fs::write(&plain, "plain").unwrap();

        std::fs::write(with_verbatim_prefix(&spaced), "spaced").unwrap();

        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain");
        assert_eq!(std::fs::read_to_string(&spaced).unwrap(), "plain");
        assert_eq!(
            std::fs::read_to_string(with_verbatim_prefix(&spaced)).unwrap(),
            "spaced"
        );
    }

    #[test]
    fn finds_names_that_end_in_a_space_or_a_dot() {
        for path in [
            "dir/report ",
            "dir /report",
            "dir./report",
            "report.",
            "dir/report. .",
            "a/.../b",
        ] {
            assert!(has_name_windows_trims(Path::new(path)), "{path}");
        }
        for path in [
            "dir/report",
            "./report",
            "../report",
            "dir/.hidden",
            "dir/a b.txt",
            " lead",
            "",
        ] {
            assert!(!has_name_windows_trims(Path::new(path)), "{path}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_long_canonical_path_gets_the_spelling_of_its_short_ancestors() {
        let directory = tempfile::tempdir().unwrap();
        let mut long_path = directory.path().to_path_buf();
        for _ in 0..8 {
            long_path.push("a".repeat(40));
        }
        std::fs::create_dir_all(&long_path).unwrap();
        let canonical = dunce::canonicalize(&long_path).unwrap();
        let ancestor = dunce::canonicalize(directory.path()).unwrap();
        assert!(!canonical.starts_with(&ancestor));

        let plain = without_verbatim_prefix(&canonical);
        assert!(plain.starts_with(&ancestor), "{}", plain.display());
        assert_eq!(without_verbatim_prefix(&ancestor), ancestor);
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_drive_letter_spelling {
    use super::*;

    #[test]
    fn writes_the_drive_letter_in_upper_case() {
        assert_eq!(
            path_to_string(&with_uppercase_drive_letter(Path::new(r"z:\Videos\Show"))),
            r"Z:\Videos\Show"
        );
        assert_eq!(path_to_string(&with_uppercase_drive_letter(Path::new(r"c:\"))), r"C:\");
    }

    #[test]
    fn keeps_every_other_path_as_it_is() {
        for path in [
            r"Z:\Videos\Show",
            r"\\server\share\Videos",
            r"\\?\c:\Videos",
            r"relative\file.txt",
            r"\rooted\file.txt",
            "",
        ] {
            assert_eq!(path_to_string(&with_uppercase_drive_letter(Path::new(path))), path);
        }
    }
}

/// Tests of input path resolution on a mapped network drive,
/// where canonicalizing gives the share path instead of the drive path.
/// They run when the `CLI_TOOLS_TEST_NETWORK_PATH` environment variable names an existing directory on such a drive,
/// for example "Z:\", and they only read that directory.
#[cfg(test)]
#[cfg(windows)]
mod test_network_path_resolution {
    use super::*;

    /// Environment variable naming an existing directory on a mapped network drive.
    const NETWORK_PATH_VARIABLE: &str = "CLI_TOOLS_TEST_NETWORK_PATH";

    /// The network directory to test with, spelled with an upper case drive letter and backslashes.
    fn network_directory() -> Option<String> {
        let directory = PathBuf::from(env::var_os(NETWORK_PATH_VARIABLE)?);
        assert!(
            is_network_path(&directory) && directory.is_dir(),
            "{NETWORK_PATH_VARIABLE} must name an existing directory on a mapped network drive"
        );
        let spelled = path_to_string(&directory);
        let (drive_letter, rest) = spelled.split_at(1);
        assert!(
            rest.starts_with(r":\"),
            "{NETWORK_PATH_VARIABLE} must start with a drive letter"
        );
        Some(format!("{}{rest}", drive_letter.to_ascii_uppercase()))
    }

    #[test]
    fn a_network_path_resolves_to_one_spelling_however_it_is_typed() {
        let Some(directory) = network_directory() else {
            return;
        };
        let expected = directory.trim_end_matches('\\').to_string();
        let expected = if expected.ends_with(':') {
            format!(r"{expected}\")
        } else {
            expected
        };
        let (drive_letter, rest) = directory.split_at(1);
        let lower_case_drive = format!("{}{rest}", drive_letter.to_ascii_lowercase());
        let typed_spellings = [
            directory.clone(),
            lower_case_drive.clone(),
            lower_case_drive.replace('\\', "/"),
            format!(r"{}\.", directory.trim_end_matches('\\')),
            format!(r"{}\missing\..", directory.trim_end_matches('\\')),
        ];

        for typed in typed_spellings {
            let resolved = resolve_input_path(Some(Path::new(&typed))).unwrap();
            assert_eq!(path_to_string(&resolved), expected, "typed as {typed}");
        }
    }
}

#[cfg(test)]
mod test_into_nfc {
    use super::*;

    #[test]
    fn keeps_ascii_and_composed_text() {
        assert_eq!(into_nfc(String::from("Plain Name.mp3")), "Plain Name.mp3");
        assert_eq!(into_nfc(String::from("Café")), "Café");
    }

    #[test]
    fn composes_decomposed_text() {
        assert_eq!(into_nfc(String::from("Cafe\u{301} A\u{30a}")), "Café Å");
    }

    #[test]
    fn keeps_empty_text() {
        assert_eq!(into_nfc(String::new()), "");
    }
}

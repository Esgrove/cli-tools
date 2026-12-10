//! Helpers for qtorrent.
//!
//! Torrent name formatting, media extension detection,
//! and moving added torrent files into the downloaded directory.

use std::borrow::Cow;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use cli_tools_dots::DotFormat;
use regex::Regex;

use crate::torrent::Torrent;

/// Name of the directory used to store torrent files that have been added to qBittorrent.
pub const DOWNLOADED_DIRECTORY_NAME: &str = "downloaded";

/// Windows error code `ERROR_INVALID_FUNCTION`, the answer of a file system that does not implement a request.
const WINDOWS_ERROR_INVALID_FUNCTION: i32 = 1;

// List of known media file extensions
const KNOWN_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "mp3", "flac", "wav", "aac", "ogg",
    "wma", "m4a", "opus", "alac", "rar", "zip", "7z", "tar", "gz", "bz2", "xz", "srt", "sub", "jpg", "jpeg", "png",
    "gif", "bmp", "webp", "tiff", "tif", "pdf", "epub", "mobi",
];

static RE_TRAILING_PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[\s._-]+)part[\s._-]+[0-9]\b$").expect("Failed to compile trailing torrent part regex")
});

/// Information about a torrent file to be added.
#[derive(Debug)]
pub struct TorrentInfo {
    /// Path to the torrent file.
    pub path: PathBuf,
    /// Parsed torrent data.
    pub torrent: Torrent,
    /// Raw torrent file bytes.
    pub bytes: Vec<u8>,
    /// Hash qBittorrent identifies the torrent by, calculated from the raw bytes (lowercase hex).
    ///
    /// It is the v1 info hash, or the v2 info hash truncated to 40 characters for a hybrid torrent.
    pub info_hash: String,
    /// Whether the original torrent has multiple files.
    pub original_is_multi_file: bool,
    /// Whether to treat this as multi-file after filtering (determines subdirectory creation).
    /// This is true only if more than one file will be included after filtering.
    pub effective_is_multi_file: bool,
    /// Custom name to rename to (None = use torrent's internal name).
    pub rename_to: Option<String>,
    /// Size of the included files.
    pub included_size: u64,
    /// Indices of files to exclude (for setting priority to 0).
    pub excluded_indices: Vec<usize>,
    /// For originally multi-file torrents that become effectively single-file,
    /// store the single included file's name to get the correct extension.
    pub single_included_file: Option<String>,
    /// Original name from torrent metadata (for file/folder renaming on disk).
    /// For single-file torrents, this is the filename.
    /// For multi-file torrents, this is the root folder name.
    pub original_name: Option<String>,
    /// Resolved tags for this torrent (from tag overwrite prefixes or default config tags).
    pub tags: Option<String>,
}

/// Summary of files skipped due to directory matching.
#[derive(Debug, Default)]
pub struct SkippedDirectorySummary {
    /// Number of files in the skipped directory.
    pub file_count: usize,
    /// Total size of all files in the skipped directory.
    pub total_size: u64,
}

/// Outcome of archiving a torrent file into the downloaded directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    /// Source torrent was published at a new path inside the downloaded directory and removed from its source.
    Moved(PathBuf),
    /// Existing archived file already had identical bytes, so only the separate source file was removed.
    RemovedDuplicate(PathBuf),
    /// Source and destination were already the same file, so nothing was changed on disk.
    AlreadyInPlace(PathBuf),
}

impl TorrentInfo {
    /// Check if all files in this torrent were excluded by filters.
    ///
    /// Returns `true` for multi-file torrents where every file was filtered out,
    /// meaning there are no files left to download.
    #[must_use]
    pub fn all_files_excluded(&self) -> bool {
        self.original_is_multi_file
            && !self.excluded_indices.is_empty()
            && self.excluded_indices.len() == self.torrent.files().len()
    }

    /// Get the display name for this torrent (`rename_to` or internal name).
    #[expect(
        clippy::option_if_let_else,
        reason = "the if let reads more clearly than map_or_else"
    )]
    #[must_use]
    pub fn display_name(&self) -> Cow<'_, str> {
        if let Some(ref name) = self.rename_to {
            Cow::Borrowed(name.as_str())
        } else if let Some(name) = self.torrent.name() {
            Cow::Borrowed(name)
        } else {
            Cow::Borrowed("unknown")
        }
    }

    /// Get the suggested name derived from the torrent filename.
    ///
    /// This returns the raw name without any filtering applied.
    /// Use `clean_suggested_name` to apply `remove_from_name` filtering.
    ///
    /// If `ignore_filename_patterns` is provided and the torrent filename contains any of these strings,
    /// the filename is ignored and the internal name is used instead.
    #[expect(
        clippy::option_if_let_else,
        reason = "the if let reads more clearly than map_or_else"
    )]
    #[must_use]
    pub fn suggested_name_raw(&self, ignore_filename_patterns: &[String]) -> Cow<'_, str> {
        // Try to get name from torrent filename first, unless it matches ignore patterns
        let torrent_filename = self.path.file_stem().and_then(|stem| stem.to_str()).filter(|filename| {
            // Skip filename if it contains any of the ignore patterns
            !ignore_filename_patterns
                .iter()
                .any(|pattern| filename.contains(pattern))
        });

        // Get the internal name from the torrent
        let internal_name = self.torrent.name();

        // For effective multi-file torrents (after filtering), this becomes the folder name
        if self.effective_is_multi_file {
            // Prefer torrent filename over internal name
            return if let Some(name) = torrent_filename {
                Cow::Borrowed(name)
            } else if let Some(name) = internal_name {
                Cow::Borrowed(name)
            } else {
                Cow::Borrowed("unknown")
            };
        }

        // For single-file torrents (or originally multi-file that became single after filtering),
        // preserve the file extension
        if let Some(filename) = torrent_filename {
            // For originally multi-file torrents that became single-file after filtering,
            // get the extension from the single included file
            let extension_source = if self.original_is_multi_file {
                self.single_included_file.as_deref()
            } else {
                internal_name
            };

            if let Some(source) = extension_source
                && let Some(extension) = Path::new(source).extension()
            {
                let extension_str = extension.to_string_lossy();
                // Check if the filename already has this extension
                if !filename
                    .to_lowercase()
                    .ends_with(&format!(".{}", extension_str.to_lowercase()))
                {
                    return Cow::Owned(format!("{filename}.{extension_str}"));
                }
            }
            return Cow::Borrowed(filename);
        }

        // Fall back to the internal name or single included file
        if let Some(ref file) = self.single_included_file {
            Cow::Borrowed(file.as_str())
        } else if let Some(name) = internal_name {
            Cow::Borrowed(name)
        } else {
            Cow::Borrowed("unknown")
        }
    }
}

impl SkippedDirectorySummary {
    /// Add a file to this summary.
    pub const fn add_file(&mut self, size: u64) {
        self.file_count += 1;
        self.total_size += size;
    }

    /// Returns "file" or "files" based on the count.
    #[must_use]
    pub const fn files_word(&self) -> &'static str {
        if self.file_count == 1 { "file" } else { "files" }
    }
}

impl ArchiveOutcome {
    /// Destination path in the downloaded directory.
    #[must_use]
    pub fn destination(&self) -> &Path {
        match self {
            Self::Moved(path) | Self::RemovedDuplicate(path) | Self::AlreadyInPlace(path) => path,
        }
    }

    /// Consume the outcome and return the destination path.
    #[must_use]
    pub fn into_destination(self) -> PathBuf {
        match self {
            Self::Moved(path) | Self::RemovedDuplicate(path) | Self::AlreadyInPlace(path) => path,
        }
    }
}

/// Extract a file extension if it looks like a real media file extension.
///
/// Only recognises known media extensions to avoid treating names like "Show.Name" as having extension "Name".
/// Also filters out purely numeric extensions (like `.15` from dates).
#[must_use]
pub fn extract_file_extension(name: &str) -> Option<String> {
    let ext = Path::new(name).extension()?.to_string_lossy().to_lowercase();

    // If the extension is purely numeric, it's likely part of a date, not a real extension
    if ext.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }

    if KNOWN_EXTENSIONS.contains(&ext.as_str()) {
        Some(ext)
    } else {
        None
    }
}

/// Insert a date before a known media file extension, or at the end if there is none.
#[must_use]
pub fn insert_date_before_extension(name: &str, date: &str) -> String {
    if extract_file_extension(name).is_some()
        && let Some((stem, extension)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        return format!("{stem}.{date}.{extension}");
    }
    format!("{name}.{date}")
}

/// Format a torrent name, removing a trailing single-digit part suffix before dot formatting.
///
/// Preserve media extensions for single-file torrents and use directory formatting for multi-file torrents.
pub fn format_torrent_name(dot_rename: &DotFormat, name: &str, is_multi_file: bool) -> String {
    let (stem, extension_suffix) = if is_multi_file {
        (name, "")
    } else if extract_file_extension(name).is_some()
        && let Some(dot_index) = name.rfind('.')
        && dot_index > 0
    {
        name.split_at(dot_index)
    } else {
        (name, "")
    };
    let cleaned_stem = RE_TRAILING_PART.replace(stem, "");

    if is_multi_file {
        dot_rename.format_directory_name(&cleaned_stem)
    } else {
        format_single_file_name(dot_rename, &format!("{cleaned_stem}{extension_suffix}"))
    }
}

/// Format a single file name, stripping extension before formatting and restoring it after.
#[must_use]
pub fn format_single_file_name(dot_rename: &DotFormat, name: &str) -> String {
    // For single files, strip the extension before formatting and restore it after.
    // DotRename expects names without extensions.
    if let Ok((stem, extension)) = cli_tools_common::get_normalized_file_name_and_extension(Path::new(name)) {
        let formatted_stem = dot_rename.format_name(&stem);
        if extension.is_empty() {
            formatted_stem
        } else {
            format!("{formatted_stem}.{extension}")
        }
    } else {
        dot_rename.format_name(name)
    }
}

/// Sanitize a custom name pasted into a rename prompt.
///
/// Removes terminal escape sequences and control characters,
/// and replaces characters that are invalid in file names with spaces
/// so text on both sides of path separators is preserved.
#[must_use]
pub fn sanitize_custom_name(name: &str) -> String {
    let mut characters = name.chars();
    let mut sanitized = String::with_capacity(name.len());
    let mut needs_separator = false;

    while let Some(character) = characters.next() {
        match character {
            '\u{1b}' => {
                let Some(sequence_type) = characters.next() else {
                    break;
                };
                match sequence_type {
                    '[' => skip_control_sequence(&mut characters),
                    ']' | 'P' | 'X' | '^' | '_' => skip_string_sequence(&mut characters),
                    _ => {}
                }
            }
            '\u{009b}' => skip_control_sequence(&mut characters),
            '\u{0090}' | '\u{009d}' | '\u{009e}' | '\u{009f}' => skip_string_sequence(&mut characters),
            character
                if character.is_whitespace()
                    || matches!(character, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') =>
            {
                needs_separator = !sanitized.is_empty();
            }
            character if character.is_control() => {}
            character => {
                if needs_separator && !sanitized.ends_with(' ') {
                    sanitized.push(' ');
                }
                sanitized.push(character);
                needs_separator = false;
            }
        }
    }

    sanitized
        .trim_matches(|character: char| character.is_whitespace() || character == '.')
        .to_string()
}

/// Restore the original file extension on a custom name if it's missing a known extension.
///
/// When a user enters a custom rename, they may omit the file extension.
/// This checks if the reference name has a known extension and the custom name does not,
/// and appends the extension if missing.
#[must_use]
pub fn restore_file_extension(custom_name: &str, reference_name: &str) -> String {
    if let Some(original_ext) = extract_file_extension(reference_name)
        && extract_file_extension(custom_name).is_none()
    {
        return format!("{custom_name}.{original_ext}");
    }
    custom_name.to_string()
}

/// Find a "downloaded" directory next to the torrent file or in its parent directory.
///
/// Checks the directory containing `torrent_path` first, then its parent directory.
/// Returns the path to the first matching directory, or `None` if neither exists.
#[must_use]
pub fn find_downloaded_directory(torrent_path: &Path) -> Option<PathBuf> {
    let parent = torrent_path.parent()?;
    let direct = parent.join(DOWNLOADED_DIRECTORY_NAME);
    if direct.is_dir() {
        return Some(direct);
    }
    let grandparent = parent.parent()?;
    let in_parent = grandparent.join(DOWNLOADED_DIRECTORY_NAME);
    if in_parent.is_dir() {
        return Some(in_parent);
    }
    None
}

/// Return the path of a torrent file in `downloaded_directory` sharing the same file name as `torrent_path`,
/// if one exists and is not `torrent_path` itself.
#[must_use]
pub fn existing_torrent_in_downloaded(downloaded_directory: &Path, torrent_path: &Path) -> Option<PathBuf> {
    let file_name = torrent_path.file_name()?;
    let target = downloaded_directory.join(file_name);
    (target.is_file() && !cli_tools_common::paths_refer_to_same_file(&target, torrent_path)).then_some(target)
}

/// Whether two torrent files have the same contents.
#[must_use]
pub fn is_duplicate_torrent_file(first: &Path, second: &Path) -> bool {
    match (std::fs::read(first), std::fs::read(second)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

/// Move a torrent file into `downloaded_directory`, preserving its file name.
///
/// Publishes atomically without overwriting existing files, retrying numbered suffixes on collision.
/// An existing byte-identical archive is kept untouched while the separate input file is removed.
///
/// # Errors
/// Returns an error if the torrent path has no file name or archiving fails.
pub fn move_torrent_to_downloaded(torrent_path: &Path, downloaded_directory: &Path) -> Result<PathBuf> {
    archive_torrent_to_downloaded(torrent_path, downloaded_directory).map(ArchiveOutcome::into_destination)
}

/// Archive a torrent file into `downloaded_directory` without overwriting any existing entry,
/// returning whether the file moved, was deduplicated, or was already in place.
///
/// # Errors
/// Returns an error if the torrent path has no file name, cannot be read, or cannot be published.
pub fn archive_torrent_to_downloaded(torrent_path: &Path, downloaded_directory: &Path) -> Result<ArchiveOutcome> {
    archive_torrent_to_downloaded_with_linker(torrent_path, downloaded_directory, |src, dst| {
        std::fs::hard_link(src, dst)
    })
}

/// Archive a torrent file using `link_file` for atomic no-replace publication, falling back to staged linking
/// or `O_EXCL` creation when needed.
fn archive_torrent_to_downloaded_with_linker(
    torrent_path: &Path,
    downloaded_directory: &Path,
    link_file: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<ArchiveOutcome> {
    let file_name = torrent_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Torrent path has no file name: {}", torrent_path.display()))?;
    let base_destination = downloaded_directory.join(file_name);
    if cli_tools_common::paths_refer_to_same_file(torrent_path, &base_destination) {
        return Ok(ArchiveOutcome::AlreadyInPlace(base_destination));
    }

    let source_meta = std::fs::symlink_metadata(torrent_path)
        .with_context(|| format!("Failed to inspect {}", torrent_path.display()))?;
    let source_is_symlink = source_meta.file_type().is_symlink();
    let source_bytes =
        std::fs::read(torrent_path).with_context(|| format!("Failed to read {}", torrent_path.display()))?;
    let stem = cli_tools_common::path_to_file_stem_string(torrent_path);
    let extension = cli_tools_common::path_to_file_extension_string(torrent_path);

    let mut suffix: u32 = 0;
    loop {
        let candidate = if suffix == 0 {
            base_destination.clone()
        } else if extension.is_empty() {
            downloaded_directory.join(format!("{stem}.{suffix}"))
        } else {
            downloaded_directory.join(format!("{stem}.{suffix}.{extension}"))
        };

        match publish_archive_candidate(
            torrent_path,
            source_is_symlink,
            &source_bytes,
            &candidate,
            downloaded_directory,
            &link_file,
        ) {
            Ok(()) => {
                if let Err(error) = std::fs::remove_file(torrent_path) {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to remove source {} after archiving to {}",
                            torrent_path.display(),
                            candidate.display()
                        )
                    });
                }
                return Ok(ArchiveOutcome::Moved(candidate));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if suffix == 0
                    && !cli_tools_common::paths_refer_to_same_file(torrent_path, &candidate)
                    && std::fs::read(&candidate).ok().as_deref() == Some(source_bytes.as_slice())
                {
                    std::fs::remove_file(torrent_path).with_context(|| {
                        format!(
                            "Failed to remove duplicate source {} matching {}",
                            torrent_path.display(),
                            candidate.display()
                        )
                    })?;
                    return Ok(ArchiveOutcome::RemovedDuplicate(candidate));
                }
                suffix = suffix
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("Exhausted unique archive names for {}", torrent_path.display()))?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to move {} to {}", torrent_path.display(), candidate.display()));
            }
        }
    }
}

/// Atomically publish `torrent_path` at `candidate` without replacing an existing file.
fn publish_archive_candidate(
    torrent_path: &Path,
    source_is_symlink: bool,
    source_bytes: &[u8],
    candidate: &Path,
    downloaded_directory: &Path,
    link_file: &impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if !source_is_symlink {
        match link_file(torrent_path, candidate) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Err(error),
            Err(error) if should_stage_archive_copy(&error) => {}
            Err(error) => return Err(error),
        }
    }

    let staged_path = write_staged_archive_file(downloaded_directory, source_bytes)?;
    let link_result = link_file(&staged_path, candidate);
    let _ = std::fs::remove_file(&staged_path);
    match link_result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
        Err(error) if should_fallback_to_exclusive_write(&error) => {
            write_archive_file_exclusive(candidate, source_bytes)
        }
        Err(error) => Err(error),
    }
}

/// Whether a direct hard-link error should fall back to staging a copy inside the destination directory.
fn should_stage_archive_copy(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::CrossesDevices || hard_links_are_unsupported(error)
}

/// Whether a same-directory hard-link error indicates the destination filesystem does not support hard links.
fn should_fallback_to_exclusive_write(error: &std::io::Error) -> bool {
    hard_links_are_unsupported(error)
}

/// Whether a hard-link error says the file system cannot create hard links.
///
/// On Windows, FAT and exFAT volumes answer with `ERROR_INVALID_FUNCTION`, which has no error kind of its own.
fn hard_links_are_unsupported(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    cfg!(windows) && error.raw_os_error() == Some(WINDOWS_ERROR_INVALID_FUNCTION)
}

/// Write `bytes` into an exclusively created hidden temporary file inside `directory`.
fn write_staged_archive_file(directory: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let mut counter: u32 = 0;
    loop {
        let candidate = directory.join(format!(".qtorrent-stage.{}.{counter}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(error);
                }
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                counter = counter.checked_add(1).ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Create `candidate` with `O_EXCL` semantics and write `bytes`, cleaning up on partial write failure.
fn write_archive_file_exclusive(candidate: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(candidate)?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        drop(file);
        let _ = std::fs::remove_file(candidate);
        return Err(error);
    }
    Ok(())
}

/// Consume a terminal control sequence through its final byte.
fn skip_control_sequence(characters: &mut impl Iterator<Item = char>) {
    for character in characters {
        if ('@'..='~').contains(&character) {
            break;
        }
    }
}

/// Consume an OSC or related terminal string sequence through its BEL or string terminator.
fn skip_string_sequence(characters: &mut impl Iterator<Item = char>) {
    let mut previous_was_escape = false;
    for character in characters {
        if matches!(character, '\u{7}' | '\u{009c}') || (previous_was_escape && character == '\\') {
            break;
        }
        previous_was_escape = character == '\u{1b}';
    }
}

#[cfg(test)]
mod test_find_downloaded_directory {
    use super::*;

    #[test]
    fn returns_directory_when_present_next_to_torrent() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let root = temporary.path();
        let downloaded = root.join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = root.join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert_eq!(find_downloaded_directory(&torrent), Some(downloaded));
    }

    #[test]
    fn returns_directory_when_present_in_parent() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let root = temporary.path();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).expect("create nested dir");
        let downloaded = root.join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = nested.join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert_eq!(find_downloaded_directory(&torrent), Some(downloaded));
    }

    #[test]
    fn prefers_sibling_directory_over_parent_directory() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let root = temporary.path();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).expect("create nested dir");
        let downloaded_sibling = nested.join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded_sibling).expect("create sibling dir");
        let downloaded_parent = root.join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded_parent).expect("create parent dir");
        let torrent = nested.join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert_eq!(find_downloaded_directory(&torrent), Some(downloaded_sibling));
    }

    #[test]
    fn returns_none_when_not_found() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert!(find_downloaded_directory(&torrent).is_none());
    }

    #[test]
    fn ignores_files_named_downloaded() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let root = temporary.path();
        let fake = root.join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::write(&fake, b"").expect("write fake file");
        let torrent = root.join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert!(find_downloaded_directory(&torrent).is_none());
    }
}

#[cfg(test)]
mod test_existing_torrent_in_downloaded {
    use super::*;

    #[test]
    fn returns_path_when_file_with_same_name_exists() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let existing = downloaded.join("example.torrent");
        std::fs::write(&existing, b"").expect("write existing file");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert_eq!(existing_torrent_in_downloaded(&downloaded, &torrent), Some(existing));
    }

    #[test]
    fn returns_none_when_no_matching_file() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert!(existing_torrent_in_downloaded(&downloaded, &torrent).is_none());
    }

    #[test]
    fn returns_none_when_torrent_is_already_in_downloaded() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = downloaded.join("example.torrent");
        std::fs::write(&torrent, b"").expect("write torrent");

        assert!(existing_torrent_in_downloaded(&downloaded, &torrent).is_none());
    }
}

#[cfg(test)]
mod test_move_torrent_to_downloaded {
    use super::*;

    #[test]
    fn moves_file_into_downloaded_directory() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"data").expect("write torrent");

        let destination = move_torrent_to_downloaded(&torrent, &downloaded).expect("move succeeds");
        assert_eq!(destination, downloaded.join("example.torrent"));
        assert!(!torrent.exists());
        assert!(destination.exists());
    }

    #[test]
    fn keeps_a_different_existing_file_and_moves_under_a_unique_name() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let existing = downloaded.join("example.torrent");
        std::fs::write(&existing, b"old").expect("write existing");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"new").expect("write torrent");

        let destination = move_torrent_to_downloaded(&torrent, &downloaded).expect("move succeeds");
        assert_ne!(destination, existing);
        assert!(!torrent.exists());
        assert_eq!(std::fs::read(&existing).expect("read existing"), b"old");
        assert_eq!(std::fs::read(&destination).expect("read destination"), b"new");
    }

    #[test]
    fn replaces_an_identical_existing_file() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let existing = downloaded.join("example.torrent");
        std::fs::write(&existing, b"same").expect("write existing");
        let torrent = temporary.path().join("example.torrent");
        std::fs::write(&torrent, b"same").expect("write torrent");

        let destination = move_torrent_to_downloaded(&torrent, &downloaded).expect("move succeeds");
        assert_eq!(destination, existing);
        assert!(!torrent.exists());
    }

    #[test]
    fn identical_torrent_files_are_duplicates() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let first = temporary.path().join("first.torrent");
        let same = temporary.path().join("same.torrent");
        let other = temporary.path().join("other.torrent");
        std::fs::write(&first, b"data").expect("write");
        std::fs::write(&same, b"data").expect("write");
        std::fs::write(&other, b"different").expect("write");

        assert!(is_duplicate_torrent_file(&first, &same));
        assert!(!is_duplicate_torrent_file(&first, &other));
    }

    #[test]
    fn leaves_file_in_place_when_already_in_downloaded_directory() {
        let temporary = tempfile::tempdir().expect("create temp dir");
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).expect("create downloaded dir");
        let torrent = downloaded.join("example.torrent");
        std::fs::write(&torrent, b"data").expect("write torrent");

        let destination = move_torrent_to_downloaded(&torrent, &downloaded).expect("move succeeds");
        assert_eq!(destination, torrent);
        assert!(destination.exists());
        let contents = std::fs::read(&destination).expect("read destination");
        assert_eq!(contents, b"data");
    }

    #[test]
    fn concurrent_archivers_preserve_all_distinct_torrents() {
        for round in 0..32 {
            let temporary = tempfile::tempdir().expect("create temp dir");
            let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
            let dir_a = temporary.path().join("a");
            let dir_b = temporary.path().join("b");
            std::fs::create_dir_all(&downloaded).unwrap();
            std::fs::create_dir_all(&dir_a).unwrap();
            std::fs::create_dir_all(&dir_b).unwrap();

            // Pre-occupy the base name on odd rounds so both threads race for the numbered suffix too.
            let mut expected = vec![b"alpha".to_vec(), b"beta".to_vec()];
            if round % 2 == 1 {
                std::fs::write(downloaded.join("Movie.torrent"), b"existing").unwrap();
                expected.push(b"existing".to_vec());
            }
            let torrent_a = dir_a.join("Movie.torrent");
            let torrent_b = dir_b.join("Movie.torrent");
            std::fs::write(&torrent_a, b"alpha").unwrap();
            std::fs::write(&torrent_b, b"beta").unwrap();

            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    barrier.wait();
                    move_torrent_to_downloaded(&torrent_a, &downloaded)
                });
                let second = scope.spawn(|| {
                    barrier.wait();
                    move_torrent_to_downloaded(&torrent_b, &downloaded)
                });
                first.join().unwrap().expect("first archive succeeds");
                second.join().unwrap().expect("second archive succeeds");
            });

            let mut archived: Vec<Vec<u8>> = std::fs::read_dir(&downloaded)
                .unwrap()
                .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
                .collect();
            archived.sort();
            expected.sort();
            assert_eq!(archived, expected, "round {round} lost an archived torrent");
        }
    }

    #[test]
    fn cross_device_staging_and_exclusive_fallback_preserve_existing_and_failure_keeps_source() {
        // Cross-device direct link falls back to staging inside downloaded_directory and linking there.
        let temporary = tempfile::tempdir().unwrap();
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).unwrap();
        let source = temporary.path().join("cross.torrent");
        std::fs::write(&source, b"cross-device").unwrap();

        let outcome = archive_torrent_to_downloaded_with_linker(&source, &downloaded, |src, dst| {
            if src == source {
                Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
            } else {
                std::fs::hard_link(src, dst)
            }
        })
        .unwrap();
        assert_eq!(outcome, ArchiveOutcome::Moved(downloaded.join("cross.torrent")));
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(downloaded.join("cross.torrent")).unwrap(),
            b"cross-device"
        );

        // Unsupported hard links fall back to O_EXCL creation and retry on collision.
        let second = temporary.path().join("cross.torrent");
        std::fs::write(&second, b"second-bytes").unwrap();
        let outcome = archive_torrent_to_downloaded_with_linker(&second, &downloaded, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        })
        .unwrap();
        assert_eq!(outcome, ArchiveOutcome::Moved(downloaded.join("cross.1.torrent")));
        assert!(!second.exists());
        assert_eq!(
            std::fs::read(downloaded.join("cross.torrent")).unwrap(),
            b"cross-device"
        );
        assert_eq!(
            std::fs::read(downloaded.join("cross.1.torrent")).unwrap(),
            b"second-bytes"
        );

        // Publication failure retains the source file untouched.
        let failing = temporary.path().join("keep.torrent");
        std::fs::write(&failing, b"keep-me").unwrap();
        let error = archive_torrent_to_downloaded_with_linker(&failing, &downloaded, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert!(error.to_string().contains("Failed to move"), "{error}");
        assert_eq!(std::fs::read(&failing).unwrap(), b"keep-me");
    }

    #[test]
    fn the_hard_link_error_of_a_fat_volume_falls_back_to_a_copy_on_windows() {
        let invalid_function = std::io::Error::from_raw_os_error(WINDOWS_ERROR_INVALID_FUNCTION);
        assert_eq!(hard_links_are_unsupported(&invalid_function), cfg!(windows));
        assert_eq!(should_stage_archive_copy(&invalid_function), cfg!(windows));
        assert_eq!(should_fallback_to_exclusive_write(&invalid_function), cfg!(windows));

        let unsupported = std::io::Error::from(std::io::ErrorKind::Unsupported);
        assert!(should_stage_archive_copy(&unsupported));
        assert!(should_fallback_to_exclusive_write(&unsupported));
        let crosses_devices = std::io::Error::from(std::io::ErrorKind::CrossesDevices);
        assert!(should_stage_archive_copy(&crosses_devices));
        assert!(!should_fallback_to_exclusive_write(&crosses_devices));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!should_stage_archive_copy(&denied));
        assert!(!should_fallback_to_exclusive_write(&denied));
    }

    #[test]
    #[cfg(windows)]
    fn archiving_survives_a_file_system_without_hard_links() {
        let temporary = tempfile::tempdir().unwrap();
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).unwrap();
        let source = temporary.path().join("show.torrent");
        std::fs::write(&source, b"torrent bytes").unwrap();

        let outcome = archive_torrent_to_downloaded_with_linker(&source, &downloaded, |_, _| {
            Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_INVALID_FUNCTION))
        })
        .unwrap();

        assert_eq!(outcome, ArchiveOutcome::Moved(downloaded.join("show.torrent")));
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(downloaded.join("show.torrent")).unwrap(),
            b"torrent bytes"
        );
        assert_eq!(std::fs::read_dir(&downloaded).unwrap().count(), 1);
    }

    #[test]
    fn identical_separate_input_reports_removed_duplicate_and_same_file_reports_already_in_place() {
        let temporary = tempfile::tempdir().unwrap();
        let downloaded = temporary.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).unwrap();
        let existing = downloaded.join("same.torrent");
        std::fs::write(&existing, b"identical").unwrap();
        let before_identity = cli_tools_common::RegularFileIdentity::capture(&existing).unwrap();

        let incoming = temporary.path().join("same.torrent");
        std::fs::write(&incoming, b"identical").unwrap();

        let duplicate = archive_torrent_to_downloaded(&incoming, &downloaded).unwrap();
        assert_eq!(duplicate, ArchiveOutcome::RemovedDuplicate(existing.clone()));
        assert!(!incoming.exists());
        assert_eq!(
            cli_tools_common::RegularFileIdentity::capture(&existing).unwrap(),
            before_identity,
            "existing archived file must stay untouched when deduplicating"
        );

        let in_place = archive_torrent_to_downloaded(&existing, &downloaded).unwrap();
        assert_eq!(in_place, ArchiveOutcome::AlreadyInPlace(existing));
    }
}

#[cfg(test)]
mod test_sanitize_custom_name {
    use super::*;

    #[test]
    fn preserves_empty_name() {
        assert_eq!(sanitize_custom_name(""), "");
    }

    #[test]
    fn preserves_plain_name() {
        assert_eq!(sanitize_custom_name("A Plain Name.mkv"), "A Plain Name.mkv");
    }

    #[test]
    fn preserves_unicode_brackets_and_valid_punctuation() {
        assert_eq!(
            sanitize_custom_name("Tést 日本語 [Group] (2026) - Part_1! & #1.mkv"),
            "Tést 日本語 [Group] (2026) - Part_1! & #1.mkv"
        );
    }

    #[test]
    fn preserves_internal_periods_but_trims_edge_periods() {
        assert_eq!(
            sanitize_custom_name("...Show.Name.S01E01.mkv..."),
            "Show.Name.S01E01.mkv"
        );
    }

    #[test]
    fn trims_leading_and_trailing_whitespace() {
        assert_eq!(sanitize_custom_name(" \t\r\n Name \u{a0} "), "Name");
    }

    #[test]
    fn collapses_mixed_whitespace_between_words() {
        assert_eq!(sanitize_custom_name("One \t\r\n  Two\u{a0}Three"), "One Two Three");
    }

    #[test]
    fn replaces_every_invalid_windows_filename_character() {
        assert_eq!(
            sanitize_custom_name("one<two>three:four\"five/six\\seven|eight?nine*ten"),
            "one two three four five six seven eight nine ten"
        );
    }

    #[test]
    fn collapses_runs_of_invalid_characters() {
        assert_eq!(sanitize_custom_name("One /\\:*?\"<>| Two"), "One Two");
    }

    #[test]
    fn does_not_add_spaces_for_invalid_characters_at_edges() {
        assert_eq!(sanitize_custom_name("/:*Name?<>|"), "Name");
    }

    #[test]
    fn preserves_text_around_path_separators_and_brackets() {
        assert_eq!(sanitize_custom_name("Creator / [Site] Title"), "Creator [Site] Title");
    }

    #[test]
    fn removes_non_whitespace_c0_control_characters() {
        assert_eq!(sanitize_custom_name("A\0\u{1}\u{8}\u{7}B\u{7f}C"), "ABC");
    }

    #[test]
    fn removes_standalone_c1_control_characters() {
        assert_eq!(sanitize_custom_name("A\u{0080}B\u{0085}C\u{009c}D"), "AB CD");
    }

    #[test]
    fn removes_bracketed_paste_and_ansi_sequences() {
        let input = "\u{1b}[200~\u{1b}[31mCreator / [Site] Title\u{1b}[0m\u{1b}[201~";

        assert_eq!(sanitize_custom_name(input), "Creator [Site] Title");
    }

    #[test]
    fn removes_csi_sequences_with_multiple_parameters() {
        let input = "Before \u{1b}[1;38;5;214mcolored\u{1b}[0m after";

        assert_eq!(sanitize_custom_name(input), "Before colored after");
    }

    #[test]
    fn removes_non_sgr_csi_sequences() {
        let input = "Name\u{1b}[2K\u{1b}[10C End";

        assert_eq!(sanitize_custom_name(input), "Name End");
    }

    #[test]
    fn removes_eight_bit_csi_sequences() {
        let input = "\u{009b}200~\u{009b}32mPasted Name\u{009b}0m\u{009b}201~";

        assert_eq!(sanitize_custom_name(input), "Pasted Name");
    }

    #[test]
    fn removes_multiple_adjacent_escape_sequences() {
        let input = "A\u{1b}[1m\u{1b}[4m\u{1b}[31mB\u{1b}[0mC";

        assert_eq!(sanitize_custom_name(input), "ABC");
    }

    #[test]
    fn removes_terminal_links_terminated_by_bell() {
        let input = "\u{1b}]8;;https://example.com\u{7}Linked Title\u{1b}]8;;\u{7}";

        assert_eq!(sanitize_custom_name(input), "Linked Title");
    }

    #[test]
    fn removes_terminal_links_terminated_by_escape_sequence() {
        let input = "\u{1b}]8;;https://example.com\u{1b}\\Linked Title\u{1b}]8;;\u{1b}\\";

        assert_eq!(sanitize_custom_name(input), "Linked Title");
    }

    #[test]
    fn removes_eight_bit_osc_terminated_by_string_terminator() {
        let input = "\u{009d}8;;https://example.com\u{009c}Linked Title\u{009d}8;;\u{009c}";

        assert_eq!(sanitize_custom_name(input), "Linked Title");
    }

    #[test]
    fn removes_device_control_and_application_program_sequences() {
        let input = "A\u{1b}Pignored\u{1b}\\B\u{1b}_ignored\u{1b}\\C";

        assert_eq!(sanitize_custom_name(input), "ABC");
    }

    #[test]
    fn removes_eight_bit_string_sequences() {
        let input = "A\u{0090}ignored\u{009c}B\u{009e}ignored\u{7}C\u{009f}ignored\u{009c}D";

        assert_eq!(sanitize_custom_name(input), "ABCD");
    }

    #[test]
    fn removes_two_character_escape_sequence() {
        assert_eq!(sanitize_custom_name("Before\u{1b}7After"), "BeforeAfter");
    }

    #[test]
    fn discards_incomplete_csi_sequence() {
        assert_eq!(sanitize_custom_name("Name\u{1b}[31"), "Name");
    }

    #[test]
    fn discards_incomplete_string_sequence() {
        assert_eq!(sanitize_custom_name("Name\u{1b}]8;;https://example.com"), "Name");
    }

    #[test]
    fn ignores_trailing_escape_character() {
        assert_eq!(sanitize_custom_name("Name\u{1b}"), "Name");
    }

    #[test]
    fn preserves_separator_when_escape_sequence_follows_invalid_character() {
        assert_eq!(sanitize_custom_name("One/\u{1b}[31mTwo\u{1b}[0m"), "One Two");
    }

    #[test]
    fn returns_empty_for_only_invalid_and_control_characters() {
        assert_eq!(sanitize_custom_name(" /\\:*?\"<>|\0\u{1b}[31m\u{1b}[0m "), "");
    }

    #[test]
    fn is_idempotent() {
        let sanitized = sanitize_custom_name(" Creator / [Site]\tTitle... ");

        assert_eq!(sanitize_custom_name(&sanitized), sanitized);
    }

    #[test]
    fn preserves_custom_name_before_restoring_extension() {
        let sanitized = sanitize_custom_name("Creator / [Site] Title");

        assert_eq!(
            restore_file_extension(&sanitized, "Suggested.Name.mkv"),
            "Creator [Site] Title.mkv"
        );
    }
}

#[cfg(test)]
mod test_restore_file_extension {
    use super::*;

    #[test]
    fn appends_extension_when_missing() {
        assert_eq!(restore_file_extension("My Movie", "Original.Name.mp4"), "My Movie.mp4");
    }

    #[test]
    fn appends_mkv_extension() {
        assert_eq!(
            restore_file_extension("Custom Name", "Some.Show.mkv"),
            "Custom Name.mkv"
        );
    }

    #[test]
    fn does_not_duplicate_same_extension() {
        assert_eq!(restore_file_extension("My Movie.mp4", "Original.mp4"), "My Movie.mp4");
    }

    #[test]
    fn preserves_different_known_extension() {
        assert_eq!(restore_file_extension("My Movie.mkv", "Original.mp4"), "My Movie.mkv");
    }

    #[test]
    fn no_extension_in_reference() {
        assert_eq!(restore_file_extension("Custom Name", "Folder Name"), "Custom Name");
    }

    #[test]
    fn unknown_extension_in_reference_ignored() {
        assert_eq!(restore_file_extension("Custom Name", "Some.Name.xyz"), "Custom Name");
    }

    #[test]
    fn handles_dotted_custom_name_without_known_extension() {
        assert_eq!(
            restore_file_extension("My.Custom.Name", "Original.Name.mp4"),
            "My.Custom.Name.mp4"
        );
    }

    #[test]
    fn handles_numeric_extension_in_reference() {
        assert_eq!(restore_file_extension("Custom Name", "Show.2024.01.15"), "Custom Name");
    }
}

#[cfg(test)]
mod test_insert_date_before_extension {
    use super::*;

    #[test]
    fn inserts_date_before_extension() {
        let result = insert_date_before_extension("Name.mp4", "2024.01.15");
        assert_eq!(result, "Name.2024.01.15.mp4");
    }

    #[test]
    fn appends_date_when_no_extension() {
        let result = insert_date_before_extension("Name", "2024.01.15");
        assert_eq!(result, "Name.2024.01.15");
    }

    #[test]
    fn handles_multiple_dots_in_name() {
        let result = insert_date_before_extension("Some.Name.Here.mp4", "2024.01.15");
        assert_eq!(result, "Some.Name.Here.2024.01.15.mp4");
    }

    #[test]
    fn appends_date_for_dotted_directory_without_known_extension() {
        let result = insert_date_before_extension("Show.Name", "2024.01.15");
        assert_eq!(result, "Show.Name.2024.01.15");
    }
}

#[cfg(test)]
mod test_extract_file_extension {
    use super::*;

    #[test]
    fn extracts_known_video_extension() {
        assert_eq!(extract_file_extension("movie.mp4"), Some("mp4".to_string()));
        assert_eq!(extract_file_extension("video.mkv"), Some("mkv".to_string()));
        assert_eq!(extract_file_extension("clip.avi"), Some("avi".to_string()));
    }

    #[test]
    fn extracts_known_audio_extension() {
        assert_eq!(extract_file_extension("song.mp3"), Some("mp3".to_string()));
        assert_eq!(extract_file_extension("track.flac"), Some("flac".to_string()));
        assert_eq!(extract_file_extension("audio.ogg"), Some("ogg".to_string()));
    }

    #[test]
    fn extracts_known_archive_extension() {
        assert_eq!(extract_file_extension("archive.rar"), Some("rar".to_string()));
        assert_eq!(extract_file_extension("files.zip"), Some("zip".to_string()));
        assert_eq!(extract_file_extension("backup.7z"), Some("7z".to_string()));
    }

    #[test]
    fn extracts_known_image_extension() {
        assert_eq!(extract_file_extension("photo.jpg"), Some("jpg".to_string()));
        assert_eq!(extract_file_extension("image.png"), Some("png".to_string()));
        assert_eq!(extract_file_extension("pic.webp"), Some("webp".to_string()));
    }

    #[test]
    fn extracts_known_document_extension() {
        assert_eq!(extract_file_extension("doc.pdf"), Some("pdf".to_string()));
        assert_eq!(extract_file_extension("book.epub"), Some("epub".to_string()));
        assert_eq!(extract_file_extension("ebook.mobi"), Some("mobi".to_string()));
    }

    #[test]
    fn returns_none_for_unknown_extension() {
        assert_eq!(extract_file_extension("Show.Name"), None);
        assert_eq!(extract_file_extension("file.xyz"), None);
        assert_eq!(extract_file_extension("document.unknown"), None);
    }

    #[test]
    fn returns_none_for_numeric_extension() {
        assert_eq!(extract_file_extension("Show.2024.01.15"), None);
        assert_eq!(extract_file_extension("File.123"), None);
        assert_eq!(extract_file_extension("Name.99"), None);
    }

    #[test]
    fn returns_none_for_no_extension() {
        assert_eq!(extract_file_extension("filename"), None);
        assert_eq!(extract_file_extension(""), None);
    }

    #[test]
    fn handles_case_insensitive_extensions() {
        assert_eq!(extract_file_extension("video.MP4"), Some("mp4".to_string()));
        assert_eq!(extract_file_extension("audio.FLAC"), Some("flac".to_string()));
        assert_eq!(extract_file_extension("image.PNG"), Some("png".to_string()));
    }

    #[test]
    fn handles_multiple_dots() {
        assert_eq!(extract_file_extension("Show.Name.S01E01.mp4"), Some("mp4".to_string()));
        assert_eq!(
            extract_file_extension("Some.File.With.Many.Dots.mkv"),
            Some("mkv".to_string())
        );
    }
}

#[cfg(test)]
mod test_skipped_directory_summary {
    use super::*;

    #[test]
    fn default_values() {
        let summary = SkippedDirectorySummary::default();
        assert_eq!(summary.file_count, 0);
        assert_eq!(summary.total_size, 0);
    }

    #[test]
    fn add_file_increments_count_and_size() {
        let mut summary = SkippedDirectorySummary::default();
        summary.add_file(100);
        assert_eq!(summary.file_count, 1);
        assert_eq!(summary.total_size, 100);
    }

    #[test]
    fn add_multiple_files() {
        let mut summary = SkippedDirectorySummary::default();
        summary.add_file(100);
        summary.add_file(200);
        summary.add_file(300);
        assert_eq!(summary.file_count, 3);
        assert_eq!(summary.total_size, 600);
    }

    #[test]
    fn files_word_singular() {
        let mut summary = SkippedDirectorySummary::default();
        summary.add_file(100);
        assert_eq!(summary.files_word(), "file");
    }

    #[test]
    fn files_word_plural_zero() {
        let summary = SkippedDirectorySummary::default();
        assert_eq!(summary.files_word(), "files");
    }

    #[test]
    fn files_word_plural_multiple() {
        let mut summary = SkippedDirectorySummary::default();
        summary.add_file(100);
        summary.add_file(200);
        assert_eq!(summary.files_word(), "files");
    }
}

#[cfg(test)]
mod test_format_torrent_name {
    use super::*;
    use cli_tools_dots::DotRenameConfig;

    #[test]
    fn removes_trailing_single_digit_parts() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);

        for suffix in ["Part 0", "Part 1", "Part 9", "part.2", "PART-3", "Part_4"] {
            assert_eq!(
                format_torrent_name(&formatter, &format!("Some Name {suffix}"), true),
                "Some Name",
                "{suffix}"
            );
            assert_eq!(
                format_torrent_name(&formatter, &format!("Some Name {suffix}.MKV"), false),
                "Some.Name.MKV",
                "{suffix}"
            );
            assert_eq!(
                format_torrent_name(&formatter, &format!("Some Name {suffix}"), false),
                "Some.Name",
                "{suffix}"
            );
        }
    }

    #[test]
    fn preserves_nonmatching_parts_and_digit_boundaries() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);

        for name in [
            "Some Name Part 12",
            "Some Name Part 1a",
            "Some Name Part a1",
            "Some Name Part 1_extra",
            "Some Name Counterpart 1",
            "Some Name Part 1 More",
        ] {
            assert_eq!(
                format_torrent_name(&formatter, name, true),
                formatter.format_directory_name(name),
                "{name}"
            );
            let filename = format!("{name}.mp4");
            assert_eq!(
                format_torrent_name(&formatter, &filename, false),
                format_single_file_name(&formatter, &filename),
                "{filename}"
            );
        }
    }

    #[test]
    fn preserves_embedded_part_words_and_multi_digit_numbers() {
        let config = DotRenameConfig::default();
        let formatter = DotFormat::new(&config);

        for (name, directory, file_stem) in [
            ("somethingpart 2020", "Somethingpart 2020", "Somethingpart.2020"),
            ("somethingpart 1", "Somethingpart 1", "Somethingpart.1"),
            ("something part 2020", "Something Part 2020", "Something.Part.2020"),
            ("something part 20", "Something Part 20", "Something.Part.20"),
        ] {
            assert_eq!(format_torrent_name(&formatter, name, true), directory, "{name}");
            assert_eq!(format_torrent_name(&formatter, name, false), file_stem, "{name}");
            assert_eq!(
                format_torrent_name(&formatter, &format!("{name}.mp4"), false),
                format!("{file_stem}.mp4"),
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod test_format_single_file_name {
    use super::*;
    use cli_tools_dots::DotRenameConfig;

    #[test]
    fn preserves_part_numbers_in_individual_torrent_files() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        assert_eq!(
            format_single_file_name(&dot_format, "Some Name Part 1.mp4"),
            "Some.Name.Part.1.mp4"
        );
    }

    #[test]
    fn formats_name_with_extension() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        let result = format_single_file_name(&dot_format, "Some Name Here.mp4");
        assert_eq!(result, "Some.Name.Here.mp4");
    }

    #[test]
    fn formats_name_without_extension() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        let result = format_single_file_name(&dot_format, "Some Name Here");
        assert_eq!(result, "Some.Name.Here");
    }

    #[test]
    fn preserves_extension_case() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        let result = format_single_file_name(&dot_format, "File Name.MKV");
        assert_eq!(result, "File.Name.MKV");
    }

    #[test]
    fn handles_multiple_spaces() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        let result = format_single_file_name(&dot_format, "File   With   Spaces.mp4");
        assert_eq!(result, "File.With.Spaces.mp4");
    }

    #[test]
    fn handles_underscores() {
        let config = DotRenameConfig::default();
        let dot_format = DotFormat::new(&config);
        let result = format_single_file_name(&dot_format, "File_With_Underscores.mp4");
        assert_eq!(result, "File.With.Underscores.mp4");
    }
}

#[cfg(test)]
pub(crate) mod test_torrent_info_helpers {
    //! Helper module to create test `TorrentInfo` instances.

    use super::*;
    use crate::torrent::{File, Torrent};
    use std::path::PathBuf;

    /// Creates a minimal single-file torrent for testing.
    pub fn create_single_file_torrent(name: &str) -> Torrent {
        let mut torrent = Torrent::default();
        torrent.info.name = Some(name.to_string());
        torrent.info.length = Some(1000);
        torrent
    }

    /// Creates a minimal multi-file torrent for testing.
    ///
    /// Returns a torrent with the given file names, each 500 bytes.
    pub fn create_multi_file_torrent(name: &str, file_names: &[&str]) -> Torrent {
        let mut torrent = Torrent::default();
        torrent.info.name = Some(name.to_string());
        torrent.info.files = Some(
            file_names
                .iter()
                .map(|file_name| File {
                    length: 500,
                    path: vec![(*file_name).to_string()],
                    ..File::default()
                })
                .collect(),
        );
        torrent
    }

    /// Creates a minimal torrent without a name.
    pub fn create_torrent_without_name() -> Torrent {
        let mut torrent = Torrent::default();
        torrent.info.length = Some(1000);
        torrent
    }

    /// Creates a `TorrentInfo` for testing.
    pub fn create_torrent_info(
        path: &str,
        torrent_name: Option<&str>,
        rename_to: Option<&str>,
        effective_is_multi_file: bool,
        original_is_multi_file: bool,
        single_included_file: Option<&str>,
    ) -> TorrentInfo {
        let torrent = torrent_name.map_or_else(create_torrent_without_name, create_single_file_torrent);
        TorrentInfo {
            path: PathBuf::from(path),
            torrent,
            bytes: vec![],
            info_hash: "abc123".to_string(),
            original_is_multi_file,
            effective_is_multi_file,
            rename_to: rename_to.map(String::from),
            included_size: 1000,
            excluded_indices: vec![],
            single_included_file: single_included_file.map(String::from),
            original_name: None,
            tags: None,
        }
    }

    /// Creates a `TorrentInfo` with specified excluded file indices for testing.
    pub fn create_torrent_info_with_exclusions(
        path: &str,
        torrent_name: &str,
        file_names: &[&str],
        excluded_indices: Vec<usize>,
        included_size: u64,
    ) -> TorrentInfo {
        let torrent = create_multi_file_torrent(torrent_name, file_names);
        TorrentInfo {
            path: PathBuf::from(path),
            torrent,
            bytes: vec![],
            info_hash: "abc123".to_string(),
            original_is_multi_file: true,
            effective_is_multi_file: excluded_indices.len() < file_names.len()
                && (file_names.len() - excluded_indices.len()) > 1,
            rename_to: None,
            included_size,
            excluded_indices,
            single_included_file: None,
            original_name: Some(torrent_name.to_string()),
            tags: None,
        }
    }
}

#[cfg(test)]
mod test_all_files_excluded {
    use crate::utils::test_torrent_info_helpers::*;

    #[test]
    fn returns_true_when_all_files_excluded() {
        let info = create_torrent_info_with_exclusions(
            "test.torrent",
            "test_folder",
            &["file1.txt", "file2.txt"],
            vec![0, 1],
            0,
        );
        assert!(info.all_files_excluded());
    }

    #[test]
    fn returns_false_when_some_files_remain() {
        let info = create_torrent_info_with_exclusions(
            "test.torrent",
            "test_folder",
            &["file1.txt", "video.mp4"],
            vec![0],
            500,
        );
        assert!(!info.all_files_excluded());
    }

    #[test]
    fn returns_false_when_no_files_excluded() {
        let info = create_torrent_info_with_exclusions(
            "test.torrent",
            "test_folder",
            &["file1.txt", "file2.txt"],
            vec![],
            1000,
        );
        assert!(!info.all_files_excluded());
    }

    #[test]
    fn returns_false_for_single_file_torrent() {
        let info = create_torrent_info("test.torrent", Some("file.txt"), None, false, false, None);
        assert!(!info.all_files_excluded());
    }
}

#[cfg(test)]
mod test_display_name {
    use crate::utils::test_torrent_info_helpers::*;

    #[test]
    fn returns_rename_to_when_set() {
        let info = create_torrent_info(
            "file.torrent",
            Some("Internal.Name.mp4"),
            Some("Custom.Name.mp4"),
            false,
            false,
            None,
        );
        assert_eq!(info.display_name(), "Custom.Name.mp4");
    }

    #[test]
    fn returns_internal_name_when_no_rename() {
        let info = create_torrent_info("file.torrent", Some("Internal.Name.mp4"), None, false, false, None);
        assert_eq!(info.display_name(), "Internal.Name.mp4");
    }

    #[test]
    fn returns_unknown_when_no_name() {
        let info = create_torrent_info("file.torrent", None, None, false, false, None);
        assert_eq!(info.display_name(), "unknown");
    }
}

#[cfg(test)]
mod test_suggested_name_raw_multi_file {
    use crate::utils::test_torrent_info_helpers::*;
    use std::path::PathBuf;

    #[test]
    fn prefers_filename_over_internal_name() {
        let info = create_torrent_info(
            "/path/to/Custom.Filename.torrent",
            Some("Internal.Name"),
            None,
            true,
            true,
            None,
        );
        assert_eq!(info.suggested_name_raw(&[]), "Custom.Filename");
    }

    #[test]
    fn falls_back_to_internal_name_when_no_filename() {
        let mut info = create_torrent_info("", Some("Internal.Name"), None, true, true, None);
        info.path = PathBuf::new();
        assert_eq!(info.suggested_name_raw(&[]), "Internal.Name");
    }

    #[test]
    fn returns_unknown_when_no_names_available() {
        let mut info = create_torrent_info("", None, None, true, true, None);
        info.path = PathBuf::new();
        assert_eq!(info.suggested_name_raw(&[]), "unknown");
    }

    #[test]
    fn ignores_filename_matching_pattern() {
        let info = create_torrent_info(
            "/path/to/[abc123].torrent",
            Some("Internal.Name"),
            None,
            true,
            true,
            None,
        );
        let patterns = vec!["[abc".to_string()];
        assert_eq!(info.suggested_name_raw(&patterns), "Internal.Name");
    }
}

#[cfg(test)]
mod test_suggested_name_raw_single_file {
    use crate::utils::test_torrent_info_helpers::*;
    use std::path::PathBuf;

    #[test]
    fn adds_extension_from_internal_name() {
        let info = create_torrent_info(
            "/path/to/Show.Name.torrent",
            Some("internal.mp4"),
            None,
            false,
            false,
            None,
        );
        assert_eq!(info.suggested_name_raw(&[]), "Show.Name.mp4");
    }

    #[test]
    fn does_not_duplicate_extension() {
        let info = create_torrent_info(
            "/path/to/Show.Name.mp4.torrent",
            Some("internal.mp4"),
            None,
            false,
            false,
            None,
        );
        assert_eq!(info.suggested_name_raw(&[]), "Show.Name.mp4");
    }

    #[test]
    fn uses_single_included_file_extension_for_filtered_multi() {
        let info = create_torrent_info(
            "/path/to/Show.Name.torrent",
            Some("FolderName"),
            None,
            false,
            true,
            Some("video.mkv"),
        );
        assert_eq!(info.suggested_name_raw(&[]), "Show.Name.mkv");
    }

    #[test]
    fn falls_back_to_internal_name() {
        let mut info = create_torrent_info("", Some("Internal.Name.mp4"), None, false, false, None);
        info.path = PathBuf::new();
        assert_eq!(info.suggested_name_raw(&[]), "Internal.Name.mp4");
    }

    #[test]
    fn falls_back_to_single_included_file() {
        let mut info = create_torrent_info("", None, None, false, true, Some("video.mkv"));
        info.path = PathBuf::new();
        assert_eq!(info.suggested_name_raw(&[]), "video.mkv");
    }

    #[test]
    fn returns_unknown_when_no_names_available() {
        let mut info = create_torrent_info("", None, None, false, false, None);
        info.path = PathBuf::new();
        assert_eq!(info.suggested_name_raw(&[]), "unknown");
    }

    #[test]
    fn case_insensitive_extension_check() {
        let info = create_torrent_info(
            "/path/to/Show.Name.MP4.torrent",
            Some("internal.mp4"),
            None,
            false,
            false,
            None,
        );
        assert_eq!(info.suggested_name_raw(&[]), "Show.Name.MP4");
    }
}

#[cfg(test)]
mod test_utils_mutation_gaps {
    use super::*;

    #[test]
    fn skip_string_sequence_stops_only_on_st_or_bel_not_lone_escape_or_backslash() {
        let mut chars = "payload\\still\x1bxstill\x1b\\after".chars();
        skip_string_sequence(&mut chars);
        assert_eq!(chars.as_str(), "after");
    }
}

/// Tests on a FAT or exFAT volume, which has no hard links.
///
/// They run when the `CLI_TOOLS_TEST_FAT_VOLUME` environment variable names the root of such a volume,
/// for example "E:\", and pass without doing anything when it is not set.
/// Each test works inside a uniquely named directory that it creates on the volume and removes again.
#[cfg(test)]
#[cfg(windows)]
mod test_fat_volume_archive {
    use tempfile::TempDir;

    use super::*;

    /// Create a uniquely named scratch directory on the configured volume, removed when dropped.
    fn fat_scratch_directory() -> Option<TempDir> {
        let root = std::env::var_os("CLI_TOOLS_TEST_FAT_VOLUME")?;
        if root.is_empty() {
            return None;
        }
        Some(
            tempfile::Builder::new()
                .prefix("cli-tools-fat-test-")
                .tempdir_in(root)
                .unwrap(),
        )
    }

    #[test]
    fn hard_link_errors_on_the_volume_fall_back_to_a_copy() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let inside = scratch.path().join("inside.torrent");
        std::fs::write(&inside, b"torrent bytes").unwrap();
        let same_volume_error = std::fs::hard_link(&inside, scratch.path().join("link.torrent")).unwrap_err();
        assert!(
            should_fallback_to_exclusive_write(&same_volume_error),
            "{same_volume_error:?}"
        );

        let temporary = tempfile::tempdir().unwrap();
        let outside = temporary.path().join("outside.torrent");
        std::fs::write(&outside, b"torrent bytes").unwrap();
        let other_volume_error = std::fs::hard_link(&outside, scratch.path().join("other.torrent")).unwrap_err();
        assert!(should_stage_archive_copy(&other_volume_error), "{other_volume_error:?}");
    }

    #[test]
    fn archiving_from_another_volume_copies_the_torrent() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("show.torrent");
        std::fs::write(&source, b"torrent bytes").unwrap();
        let downloaded = scratch.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).unwrap();

        let outcome = archive_torrent_to_downloaded(&source, &downloaded).unwrap();

        assert_eq!(outcome, ArchiveOutcome::Moved(downloaded.join("show.torrent")));
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(downloaded.join("show.torrent")).unwrap(),
            b"torrent bytes"
        );
        assert_eq!(std::fs::read_dir(&downloaded).unwrap().count(), 1);
    }

    #[test]
    fn archiving_inside_the_volume_copies_the_torrent() {
        let Some(scratch) = fat_scratch_directory() else {
            return;
        };
        let source = scratch.path().join("show.torrent");
        std::fs::write(&source, b"torrent bytes").unwrap();
        let downloaded = scratch.path().join(DOWNLOADED_DIRECTORY_NAME);
        std::fs::create_dir(&downloaded).unwrap();

        let outcome = archive_torrent_to_downloaded(&source, &downloaded).unwrap();

        assert_eq!(outcome, ArchiveOutcome::Moved(downloaded.join("show.torrent")));
        assert!(!source.exists());
        assert_eq!(
            std::fs::read(downloaded.join("show.torrent")).unwrap(),
            b"torrent bytes"
        );
        assert_eq!(std::fs::read_dir(&downloaded).unwrap().count(), 1);
    }
}

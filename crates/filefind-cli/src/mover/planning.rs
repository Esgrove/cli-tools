//! Planning a move: which files to move, which to skip and why, and the disk space that they need.
//!
//! Filters the candidates against the destination and against each other,
//! and normalizes the forms that Windows paths come in so that they can be compared.

use std::fs;
#[cfg(not(windows))]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cli_tools_common::{format_size, nearest_existing_directory, try_available_disk_space};
#[cfg(windows)]
use filefind_common::get_volume_prefix;
#[cfg(test)]
use filefind_common::types::FileEntry;
use filefind_common::{extract_drive_letter, get_unc_for_drive, strip_prefix_ignore_case};

use super::MoveCandidate;

/// A file that was skipped during the move, with the reason.
pub(super) struct SkippedFile {
    /// Full path of the skipped file.
    pub(super) path: String,
    /// Why the file was skipped.
    pub(super) reason: SkipReason,
}

/// Result of filtering files before a move operation.
pub(super) struct FilterResult<'a, T> {
    /// Files that need to be moved.
    pub(super) files_to_move: Vec<&'a T>,
    /// Number of files already located in the destination directory.
    pub(super) already_at_destination: u64,
    /// Files that were skipped because they could not be moved.
    pub(super) skipped_files: Vec<SkippedFile>,
}

/// Reason a file was skipped during the move operation.
#[derive(Debug)]
pub(super) enum SkipReason {
    /// Another search result has the same filename (duplicate).
    DuplicateName,
    /// A file with the same name already exists at the destination (no --force).
    ExistsAtDestination,
    /// Another cli-tools process holds a lock on the file, named by the tool holding it.
    LockedByOtherTool(String),
}

/// Return the current on-disk byte length of `candidate`, falling back to its indexed size if metadata is unavailable.
pub(super) fn candidate_live_size(candidate: &MoveCandidate) -> u64 {
    fs::symlink_metadata(&candidate.source_path).map_or(candidate.entry.size, |metadata| metadata.len())
}

/// Calculate the total size of move candidates that require a cross-device copy.
///
/// Same-device moves are renames, which are instant and consume no additional disk space.
/// Only cross-device moves need free space at the destination for the copied data.
///
/// Compares volume prefixes (drive letter or UNC server/share) of each source against the destination,
/// and counts a file whose prefix is unknown as cross-device.
#[cfg(windows)]
pub(super) fn cross_device_candidate_size(candidates: &[&MoveCandidate], destination: &Path) -> u64 {
    let dest_prefix = get_volume_prefix(&destination.to_string_lossy());

    candidates
        .iter()
        .filter(|candidate| {
            let source_prefix = get_volume_prefix(&candidate.source_path.to_string_lossy());
            match (&source_prefix, &dest_prefix) {
                (Some(source), Some(dest)) => source != dest,
                _ => true,
            }
        })
        .map(|candidate| candidate_live_size(candidate))
        .sum()
}

/// Calculate the total size of move candidates that require a cross-device copy.
///
/// Same-device moves are renames, which are instant and consume no additional disk space.
/// Only cross-device moves need free space at the destination for the copied data.
///
/// Compares filesystem device ids of each source against the destination,
/// which is exact for any mount layout, and counts a file whose device is unknown as cross-device.
#[cfg(not(windows))]
pub(super) fn cross_device_candidate_size(candidates: &[&MoveCandidate], destination: &Path) -> u64 {
    let destination_device = fs::metadata(nearest_existing_directory(destination))
        .ok()
        .map(|metadata| metadata.dev());

    candidates
        .iter()
        .filter(|candidate| {
            let source_device = fs::symlink_metadata(&candidate.source_path)
                .ok()
                .map(|metadata| metadata.dev());
            match (source_device, destination_device) {
                (Some(source), Some(destination)) => source != destination,
                _ => true,
            }
        })
        .map(|candidate| candidate_live_size(candidate))
        .sum()
}

/// Filter move candidates to determine which ones need to be moved.
pub(super) fn filter_candidates<'a>(
    candidates: &'a [MoveCandidate],
    destination: &Path,
    force_overwrite: bool,
) -> FilterResult<'a, MoveCandidate> {
    let case_sensitive = destination_is_case_sensitive(destination);
    filter_candidates_with_case_sensitivity(candidates, destination, force_overwrite, case_sensitive)
}

/// Check if there is enough disk space at the destination.
///
/// # Errors
/// Returns an error if the space cannot be determined or is insufficient.
pub(super) fn check_disk_space(destination: &Path, required_bytes: u64) -> Result<()> {
    let available = try_available_disk_space(&nearest_existing_directory(destination))?;
    ensure_enough_space(required_bytes, available)
}

/// Resolve `destination` for reliable path comparison, also while it does not exist yet.
///
/// The nearest existing directory above it is canonicalized, and the missing part is appended as written.
///
/// # Errors
/// Returns an error if no directory above `destination` exists or can be resolved.
pub(super) fn resolve_destination(destination: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(destination)
        .with_context(|| format!("Failed to resolve destination path: {}", destination.display()))?;
    let existing = nearest_existing_directory(&absolute);
    let Ok(missing) = absolute.strip_prefix(&existing) else {
        bail!("The destination is on no available drive: {}", destination.display());
    };
    let canonical = existing
        .canonicalize()
        .with_context(|| format!("Failed to resolve destination path: {}", existing.display()))?;
    let resolved = normalize_destination(&canonical, destination);
    if missing.as_os_str().is_empty() {
        Ok(resolved)
    } else {
        Ok(resolved.join(missing))
    }
}

/// Filter files to determine which ones need to be moved.
///
/// Removes files already in the destination directory or its subdirectories
/// and handles duplicate filenames by keeping only the first occurrence.
/// When `force_overwrite` is false, also skips files whose name already exists at the destination.
#[cfg(test)]
pub(super) fn filter_files<'a>(
    files: &'a [FileEntry],
    destination: &Path,
    force_overwrite: bool,
) -> FilterResult<'a, FileEntry> {
    let case_sensitive = destination_is_case_sensitive(destination);
    filter_files_with_case_sensitivity(files, destination, force_overwrite, case_sensitive)
}

/// Normalize a canonicalized destination path back to drive-letter form.
///
/// On Windows, [`std::path::Path::canonicalize`]
/// converts mapped network drives to their UNC form with a `\\?\UNC\` prefix
/// (e.g., `Z:\DATA` becomes `\\?\UNC\192.168.1.107\NAS\DATA`).
/// This breaks string comparisons against database paths which use drive letters.
///
/// This function converts the canonicalized path back to the
/// drive-letter form by looking up the original path's drive mapping.
/// If no mapping is found, it at least normalizes the `\\?\UNC\` prefix to `\\` and strips plain `\\?\`.
fn normalize_destination(canonical: &Path, original: &Path) -> PathBuf {
    let canonical_str = canonical.to_string_lossy();

    // Handle \\?\UNC\server\share\path → \\server\share\path
    if let Some(unc_rest) = canonical_str.strip_prefix(r"\\?\UNC\") {
        let unc_path = format!(r"\\{unc_rest}");

        // Try to resolve back to the original drive letter
        if let Some(drive) = extract_drive_letter(original)
            && let Some(unc_root) = get_unc_for_drive(drive)
            && let Some(drive_path) = replace_unc_root_with_drive(&unc_path, &unc_root, drive)
        {
            return drive_path;
        }

        return PathBuf::from(unc_path);
    }

    // Handle \\?\C:\path → C:\path for local drives
    if let Some(rest) = canonical_str.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.to_string());
    }

    canonical.to_path_buf()
}

/// Filter move candidates with explicit destination case sensitivity.
fn filter_candidates_with_case_sensitivity<'a>(
    candidates: &'a [MoveCandidate],
    destination: &Path,
    force_overwrite: bool,
    case_sensitive: bool,
) -> FilterResult<'a, MoveCandidate> {
    filter_items_with_case_sensitivity(
        candidates,
        destination,
        force_overwrite,
        case_sensitive,
        |candidate| candidate.source_path.as_path(),
        |candidate| candidate.display_path.as_str(),
    )
}

/// Filter file entries with explicit destination case sensitivity.
#[cfg(test)]
fn filter_files_with_case_sensitivity<'a>(
    files: &'a [FileEntry],
    destination: &Path,
    force_overwrite: bool,
    case_sensitive: bool,
) -> FilterResult<'a, FileEntry> {
    filter_items_with_case_sensitivity(
        files,
        destination,
        force_overwrite,
        case_sensitive,
        |entry| Path::new(&entry.full_path),
        |entry| entry.full_path.as_str(),
    )
}

/// Shared filtering logic for both `MoveCandidate` and raw `FileEntry` slices.
fn filter_items_with_case_sensitivity<'a, T>(
    items: &'a [T],
    destination: &Path,
    force_overwrite: bool,
    case_sensitive: bool,
    source_path_of: impl Fn(&'a T) -> &'a Path,
    display_path_of: impl Fn(&'a T) -> &'a str,
) -> FilterResult<'a, T> {
    let dest_normalized = normalize_path_for_prefix_check(&destination.to_string_lossy(), case_sensitive);

    let mut files_to_move = Vec::new();
    let mut already_at_destination: u64 = 0;
    let mut skipped_files = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    for item in items {
        let source_path = source_path_of(item);
        let display_path = display_path_of(item);

        // Do not flatten files that are already anywhere in the destination tree.
        if is_within_destination(source_path, destination, &dest_normalized, case_sensitive) {
            already_at_destination += 1;
            continue;
        }

        // Check for duplicate filenames across search results (keep first occurrence).
        let raw_name = source_path
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        let name_key = if case_sensitive {
            raw_name.clone()
        } else {
            raw_name.to_lowercase()
        };

        if !seen_names.insert(name_key) {
            skipped_files.push(SkippedFile {
                path: display_path.to_string(),
                reason: SkipReason::DuplicateName,
            });
            continue;
        }

        // Check if any directory entry (including a dangling symlink) already exists at the destination.
        let dest_file = destination.join(&raw_name);
        if fs::symlink_metadata(&dest_file).is_ok() {
            if cli_tools_common::paths_refer_to_same_entry(source_path, &dest_file) {
                already_at_destination += 1;
                continue;
            }

            if !force_overwrite {
                skipped_files.push(SkippedFile {
                    path: display_path.to_string(),
                    reason: SkipReason::ExistsAtDestination,
                });
                continue;
            }
        }

        files_to_move.push(item);
    }

    FilterResult {
        files_to_move,
        already_at_destination,
        skipped_files,
    }
}

/// Determine whether `destination` lives on a case-sensitive filesystem.
fn destination_is_case_sensitive(destination: &Path) -> bool {
    let destination_str = destination.to_string_lossy();
    if is_windows_style_path(&destination_str) {
        return false;
    }
    cli_tools_common::directory_is_case_sensitive(&nearest_existing_directory(destination))
        .unwrap_or(cfg!(target_os = "linux"))
}

/// Return whether `path` uses a Windows drive letter, UNC prefix, or extended-length prefix.
fn is_windows_style_path(path: &str) -> bool {
    path.starts_with(r"\\") || extract_drive_letter(Path::new(path)).is_some()
}

/// Return whether `source_path` already sits inside `destination` or one of its subdirectories.
fn is_within_destination(source_path: &Path, destination: &Path, dest_normalized: &str, case_sensitive: bool) -> bool {
    let Some(source_parent) = source_path.parent() else {
        return false;
    };

    if cli_tools_common::relative_path_within(source_parent, destination).is_some() {
        return true;
    }

    let parent_normalized = normalize_path_for_prefix_check(&source_parent.to_string_lossy(), case_sensitive);
    Path::new(&parent_normalized).starts_with(Path::new(dest_normalized))
}

/// Check that the required number of bytes fits in the available space.
///
/// # Errors
/// Returns an error showing the required and available space and the shortfall when the space is insufficient.
fn ensure_enough_space(required_bytes: u64, available_bytes: u64) -> Result<()> {
    if available_bytes < required_bytes {
        bail!(
            "Not enough disk space at destination.\nRequired: {}\nAvailable: {}\nShortfall: {}",
            format_size(required_bytes),
            format_size(available_bytes),
            format_size(required_bytes - available_bytes)
        );
    }

    Ok(())
}

/// Replace the UNC root of a path with a drive letter, e.g. `\\server\share\dir` → `Z:\dir`.
///
/// The UNC root is matched case-insensitively.
/// Returns `None` if `unc_path` does not start with `unc_root`.
fn replace_unc_root_with_drive(unc_path: &str, unc_root: &str, drive: char) -> Option<std::path::PathBuf> {
    strip_prefix_ignore_case(unc_path, &unc_root.to_lowercase())
        .map(|remainder| std::path::PathBuf::from(format!("{drive}:{remainder}")))
}

/// Normalize a path string by stripping any Windows extended-length prefix,
/// optionally folding case for case-insensitive filesystems.
fn normalize_path_for_prefix_check(path: &str, case_sensitive: bool) -> String {
    if !case_sensitive {
        return normalize_extended_prefix(path);
    }
    path.strip_prefix(r"\\?\UNC\").map_or_else(
        || path.strip_prefix(r"\\?\").unwrap_or(path).to_string(),
        |unc_rest| format!(r"\\{unc_rest}"),
    )
}

/// Normalize a path string by stripping the `\\?\` or `\\?\UNC\` extended-length prefix
/// and lowercasing for case-insensitive comparison.
///
/// - `\\?\UNC\server\share\path` → `\\server\share\path`
/// - `\\?\C:\path` → `c:\path`
/// - `C:\path` → `c:\path`
fn normalize_extended_prefix(path: &str) -> String {
    path.strip_prefix(r"\\?\UNC\").map_or_else(
        || {
            path.strip_prefix(r"\\?\")
                .map_or_else(|| path.to_lowercase(), str::to_lowercase)
        },
        |unc_rest| format!(r"\\{}", unc_rest.to_lowercase()),
    )
}

#[cfg(test)]
mod test_planning {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::test_utils::{make_file, native_path};

    // The volume-prefix comparison tests are Windows-only.
    // The Unix implementation compares real device ids, tested with tempdir below.

    /// Cross-device size of index entries whose files are read at their indexed paths.
    fn cross_device_size(files: &[&FileEntry], destination: &Path) -> u64 {
        let candidates: Vec<MoveCandidate> = files
            .iter()
            .map(|file| MoveCandidate::from_mapped((*file).clone(), file.full_path.clone()))
            .collect();
        cross_device_candidate_size(&candidates.iter().collect::<Vec<_>>(), destination)
    }

    #[test]
    fn test_candidate_live_size_prefers_the_size_on_disk() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let path = temp_dir.path().join("grown.txt");
        fs::write(&path, b"data").expect("failed to write test file");
        let missing = temp_dir.path().join("missing.txt");

        for (path, expected) in [(path, 4), (missing, 1000)] {
            let path = path.to_string_lossy();
            let candidate = MoveCandidate::from_mapped(make_file("file.txt", &path, 1000), path.to_string());
            assert_eq!(candidate_live_size(&candidate), expected, "{path}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_all_same_volume() {
        let destination = PathBuf::from(r"C:\dest");
        let files = [
            make_file("a.txt", r"C:\source\a.txt", 1000),
            make_file("b.txt", r"C:\other\b.txt", 2000),
        ];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // All files on C:, destination on C: no space needed
        assert_eq!(cross_device_size(&refs, &destination), 0);
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_all_different_volume() {
        let destination = PathBuf::from(r"D:\dest");
        let files = [
            make_file("a.txt", r"C:\source\a.txt", 1000),
            make_file("b.txt", r"E:\other\b.txt", 2000),
        ];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // All files on different volumes than D: full size needed
        assert_eq!(cross_device_size(&refs, &destination), 3000);
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_mixed_volumes() {
        let destination = PathBuf::from(r"C:\dest");
        let files = [
            make_file("a.txt", r"C:\source\a.txt", 1000),
            make_file("b.txt", r"D:\other\b.txt", 2000),
            make_file("c.txt", r"C:\more\c.txt", 3000),
        ];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // Only b.txt (on D:) needs space
        assert_eq!(cross_device_size(&refs, &destination), 2000);
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_unc_destination() {
        let destination = PathBuf::from(r"\\server\share\dest");
        let files = [
            make_file("a.txt", r"\\server\share\source\a.txt", 1000),
            make_file("b.txt", r"C:\local\b.txt", 2000),
        ];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // a.txt is on same UNC share, b.txt is cross-device
        assert_eq!(cross_device_size(&refs, &destination), 2000);
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_with_canonicalized_destination() {
        // Destination has \\?\ prefix from canonicalize, source does not
        let destination = PathBuf::from(r"\\?\C:\dest");
        let files = [make_file("a.txt", r"C:\source\a.txt", 5000)];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // Both resolve to c: same volume, no space needed
        assert_eq!(cross_device_size(&refs, &destination), 0);
    }

    #[test]
    fn test_cross_device_size_empty_files() {
        let destination = PathBuf::from(r"C:\dest");
        let files: Vec<FileEntry> = Vec::new();
        let refs: Vec<&FileEntry> = files.iter().collect();

        assert_eq!(cross_device_size(&refs, &destination), 0);
    }

    #[test]
    #[cfg(windows)]
    fn test_cross_device_size_unknown_prefix_conservative() {
        // Files with unrecognizable paths should be counted conservatively
        let destination = PathBuf::from(r"C:\dest");
        let files = [make_file("a.txt", "relative/path/a.txt", 1000)];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // Unknown prefix → conservatively assumed cross-device
        assert_eq!(cross_device_size(&refs, &destination), 1000);
    }

    #[test]
    #[cfg(not(windows))]
    fn test_cross_device_size_same_device() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_path = temp_dir.path().join("a.txt");
        fs::write(&source_path, b"data").expect("failed to write test file");
        let destination = temp_dir.path().join("dest");
        fs::create_dir(&destination).expect("failed to create destination");

        let files = [make_file("a.txt", &source_path.to_string_lossy(), 1000)];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // Source and destination share a filesystem. No space needed
        assert_eq!(cross_device_size(&refs, &destination), 0);
    }

    #[test]
    #[cfg(not(windows))]
    fn test_cross_device_size_missing_source_conservative() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let missing_path = temp_dir.path().join("does_not_exist.txt");

        let files = [make_file("does_not_exist.txt", &missing_path.to_string_lossy(), 1000)];
        let refs: Vec<&FileEntry> = files.iter().collect();

        // Unknown device id → conservatively assumed cross-device
        assert_eq!(cross_device_size(&refs, temp_dir.path()), 1000);
    }

    #[test]
    fn test_filter_files_removes_duplicates() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let first_path = native_path(&["source1", "file.txt"]);
        let files = vec![
            make_file("file.txt", &first_path, 100),
            make_file("file.txt", &native_path(&["source2", "file.txt"]), 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, first_path);
        assert_eq!(result.already_at_destination, 0);
        assert_eq!(result.skipped_files.len(), 1);
        assert!(matches!(result.skipped_files[0].reason, SkipReason::DuplicateName));
    }

    #[test]
    fn test_filter_files_tracks_already_at_destination() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let source_path = native_path(&["source", "file2.txt"]);
        let files = vec![
            make_file("file1.txt", &native_path(&["dest", "file1.txt"]), 100),
            make_file("file2.txt", &source_path, 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, source_path);
        assert_eq!(result.already_at_destination, 1);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_tracks_files_in_destination_subdirectories() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let nested_path = native_path(&["dest", "subdir", "nested.txt"]);
        let sibling_path = native_path(&["destination", "sibling.txt"]);
        let files = vec![
            make_file("nested.txt", &nested_path, 100),
            make_file("sibling.txt", &sibling_path, 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, sibling_path);
        assert_eq!(result.already_at_destination, 1);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_empty_input() {
        let destination = PathBuf::from("C:\\dest");
        let files: Vec<FileEntry> = Vec::new();

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(result.already_at_destination, 0);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_all_unique() {
        let destination = PathBuf::from("C:\\dest");
        let files = vec![
            make_file("file1.txt", "C:\\source\\file1.txt", 100),
            make_file("file2.txt", "C:\\source\\file2.txt", 200),
            make_file("file3.txt", "C:\\other\\file3.txt", 300),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 3);
        assert_eq!(result.already_at_destination, 0);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_duplicates_skipped_regardless_of_force() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let first_path = native_path(&["source1", "file.txt"]);
        let files = vec![
            make_file("file.txt", &first_path, 100),
            make_file("file.txt", &native_path(&["source2", "file.txt"]), 200),
        ];

        // Even with force=true, duplicate names from search results should be skipped
        let result = filter_files(&files, &destination, true);

        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, first_path);
        assert_eq!(result.skipped_files.len(), 1);
        assert!(matches!(result.skipped_files[0].reason, SkipReason::DuplicateName));
    }

    #[test]
    fn test_filter_files_already_at_destination_regardless_of_force() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let files = vec![make_file("file1.txt", &native_path(&["dest", "file1.txt"]), 100)];

        // Even with force=true, files already at destination are counted, not skipped
        let result = filter_files(&files, &destination, true);

        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(result.already_at_destination, 1);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_mixed_reasons() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let second_path = native_path(&["source1", "file2.txt"]);
        let third_path = native_path(&["other", "file3.txt"]);
        let files = vec![
            make_file("file1.txt", &native_path(&["dest", "file1.txt"]), 100),
            make_file("file2.txt", &second_path, 200),
            make_file("file2.txt", &native_path(&["source2", "file2.txt"]), 300),
            make_file("file3.txt", &third_path, 400),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 2);
        assert_eq!(result.files_to_move[0].full_path, second_path);
        assert_eq!(result.files_to_move[1].full_path, third_path);
        assert_eq!(result.already_at_destination, 1);
        assert_eq!(result.skipped_files.len(), 1);
        assert!(matches!(result.skipped_files[0].reason, SkipReason::DuplicateName));
    }

    #[test]
    fn test_filter_files_all_at_destination() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let files = vec![
            make_file("a.txt", &native_path(&["dest", "a.txt"]), 100),
            make_file("b.txt", &native_path(&["dest", "b.txt"]), 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(result.already_at_destination, 2);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_force_allows_existing_at_destination() {
        // Create a real temp directory so the exists() check inside filter_files works
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let destination = temp_dir.path().to_path_buf();

        // Create a file at the destination so exists() returns true
        let existing_file = destination.join("report.txt");
        fs::write(&existing_file, "existing content").expect("failed to write test file");

        let source_path = native_path(&["other", "report.txt"]);
        let files = vec![make_file("report.txt", &source_path, 500)];

        // Without force: file is skipped because it exists at destination
        let result = filter_files(&files, &destination, false);
        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(result.skipped_files.len(), 1);
        assert!(matches!(
            result.skipped_files[0].reason,
            SkipReason::ExistsAtDestination
        ));

        // With force: file is NOT skipped, it passes through
        let result_force = filter_files(&files, &destination, true);
        assert_eq!(result_force.files_to_move.len(), 1);
        assert_eq!(result_force.files_to_move[0].full_path, source_path);
        assert!(result_force.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_case_insensitive_duplicates() {
        let destination = PathBuf::from(native_path(&["dest"]));
        let first_path = native_path(&["source1", "Report.TXT"]);
        let files = vec![
            make_file("Report.TXT", &first_path, 100),
            make_file("report.txt", &native_path(&["source2", "report.txt"]), 200),
            make_file("REPORT.txt", &native_path(&["source3", "REPORT.txt"]), 300),
        ];

        let result = filter_files(&files, &destination, false);

        // Only the first occurrence should pass. The rest are case-insensitive duplicates
        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, first_path);
        assert_eq!(result.skipped_files.len(), 2);
        assert!(matches!(result.skipped_files[0].reason, SkipReason::DuplicateName));
        assert!(matches!(result.skipped_files[1].reason, SkipReason::DuplicateName));
    }

    #[test]
    #[cfg(windows)]
    fn test_filter_files_with_unc_prefix_destination() {
        // Simulate a canonicalized Windows path with \\?\ prefix
        let destination = PathBuf::from(r"\\?\C:\dest");
        let files = vec![
            // Source file whose parent matches the destination when prefix is stripped
            make_file("file1.txt", r"C:\dest\file1.txt", 100),
            // Source file from a different directory
            make_file("file2.txt", r"C:\source\file2.txt", 200),
        ];

        let result = filter_files(&files, &destination, false);

        // file1.txt should be recognized as already at destination despite prefix mismatch
        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, r"C:\source\file2.txt");
        assert_eq!(result.already_at_destination, 1);
    }

    #[test]
    #[cfg(windows)]
    fn test_filter_files_with_unc_prefix_source() {
        // Destination without prefix, source path with prefix
        let destination = PathBuf::from(r"C:\dest");
        let files = vec![
            make_file("file1.txt", r"\\?\C:\dest\file1.txt", 100),
            make_file("file2.txt", r"C:\source\file2.txt", 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, r"C:\source\file2.txt");
        assert_eq!(result.already_at_destination, 1);
    }

    #[test]
    fn test_filter_files_force_with_already_at_dest_and_same_name_source() {
        // Edge case: a file named X is already at destination,
        // AND another file named X exists in a different source directory.
        // With force=true, the source file should be allowed through
        // (it will overwrite the one at the destination during the actual move).
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let destination = temp_dir.path().to_path_buf();

        // Create the file that's "already at destination"
        let existing = destination.join("data.bin");
        fs::write(&existing, "original").expect("failed to write test file");

        let dest_file_path = destination.join("data.bin").to_string_lossy().to_string();
        let incoming_path = native_path(&["incoming", "data.bin"]);
        let files = vec![
            // This file IS in the destination directory
            make_file("data.bin", &dest_file_path, 100),
            // This file has the same name but lives elsewhere
            make_file("data.bin", &incoming_path, 500),
        ];

        // With force=true:
        // - First entry: already at destination (counted, not in seen_names)
        // - Second entry: not a duplicate (seen_names is empty), force skips exists check
        let result = filter_files(&files, &destination, true);
        assert_eq!(result.already_at_destination, 1);
        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, incoming_path);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_filter_files_no_force_with_already_at_dest_and_same_name_source() {
        // Same scenario as above, but without force.
        // The source file should be skipped because it already exists at the destination.
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let destination = temp_dir.path().to_path_buf();

        let existing = destination.join("data.bin");
        fs::write(&existing, "original").expect("failed to write test file");

        let dest_file_path = destination.join("data.bin").to_string_lossy().to_string();
        let files = vec![
            make_file("data.bin", &dest_file_path, 100),
            make_file("data.bin", &native_path(&["incoming", "data.bin"]), 500),
        ];

        let result = filter_files(&files, &destination, false);
        assert_eq!(result.already_at_destination, 1);
        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(result.skipped_files.len(), 1);
        assert!(matches!(
            result.skipped_files[0].reason,
            SkipReason::ExistsAtDestination
        ));
    }

    #[test]
    fn test_filter_files_three_duplicates_different_cases() {
        // Verify that duplicate detection works across many case variants
        let destination = PathBuf::from(native_path(&["dest"]));
        let first_readme_path = native_path(&["a", "readme.md"]);
        let other_path = native_path(&["e", "other.txt"]);
        let files = vec![
            make_file("readme.md", &first_readme_path, 10),
            make_file("README.MD", &native_path(&["b", "README.MD"]), 20),
            make_file("Readme.Md", &native_path(&["c", "Readme.Md"]), 30),
            make_file("ReadMe.md", &native_path(&["d", "ReadMe.md"]), 40),
            make_file("other.txt", &other_path, 50),
        ];

        let result = filter_files(&files, &destination, false);

        // Only the first readme and other.txt should pass
        assert_eq!(result.files_to_move.len(), 2);
        assert_eq!(result.files_to_move[0].full_path, first_readme_path);
        assert_eq!(result.files_to_move[1].full_path, other_path);
        // 3 duplicates skipped
        assert_eq!(result.skipped_files.len(), 3);
        for skipped in &result.skipped_files {
            assert!(matches!(skipped.reason, SkipReason::DuplicateName));
        }
    }

    #[test]
    fn test_filter_files_already_at_destination_not_counted_as_duplicate() {
        // A file at the destination should NOT poison the seen_names set.
        // A different source file with the same name should still be considered for moving
        // (subject to force/exists checks).
        let destination = PathBuf::from(native_path(&["dest"]));
        let files = vec![
            make_file("shared.txt", &native_path(&["dest", "shared.txt"]), 100),
            make_file("shared.txt", &native_path(&["incoming", "shared.txt"]), 200),
            make_file("unique.txt", &native_path(&["incoming", "unique.txt"]), 300),
        ];

        // Without force: incoming/shared.txt would be caught by exists-at-dest if the directory existed,
        // but since the destination directory doesn't really exist on disk,
        // the exists() check returns false and the file passes through.
        let result = filter_files(&files, &destination, false);
        assert_eq!(result.already_at_destination, 1);
        // incoming/shared.txt passes (not a seen_names duplicate, dest doesn't exist on disk)
        // unique.txt passes
        assert_eq!(result.files_to_move.len(), 2);
        assert!(result.skipped_files.is_empty());
    }

    #[test]
    fn test_get_available_space_temp_dir() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let available = try_available_disk_space(temp_dir.path()).expect("failed to get available space");
        // Any real filesystem should report some available space
        assert!(available > 0, "Available space should be greater than 0");
    }

    #[test]
    fn test_get_available_space_root_drive() {
        // The current directory's drive root should always be accessible
        let current_dir = std::env::current_dir().expect("failed to get current dir");
        let available = try_available_disk_space(&current_dir).expect("failed to get available space");
        assert!(
            available > 0,
            "Available space on current drive should be greater than 0"
        );
    }

    #[test]
    fn test_check_disk_space_sufficient() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        // Requesting 1 byte should always succeed on a real filesystem
        let result = check_disk_space(temp_dir.path(), 1);
        assert!(result.is_ok(), "1 byte should fit on any filesystem");
    }

    #[test]
    fn test_check_disk_space_zero_bytes() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let result = check_disk_space(temp_dir.path(), 0);
        assert!(result.is_ok(), "0 bytes required should always succeed");
    }

    #[test]
    fn test_check_disk_space_insufficient() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        // Request an absurdly large amount that no disk could have
        let result = check_disk_space(temp_dir.path(), u64::MAX);
        assert!(result.is_err(), "u64::MAX bytes should exceed any disk");

        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("Not enough disk space"),
            "Error should mention insufficient disk space, got: {error_message}"
        );
        assert!(error_message.contains("Required"), "Error should show required space");
        assert!(error_message.contains("Available"), "Error should show available space");
        assert!(error_message.contains("Shortfall"), "Error should show shortfall");
    }

    #[test]
    fn test_ensure_enough_space_exactly_available() {
        let result = ensure_enough_space(1_000_000, 1_000_000);
        assert!(result.is_ok(), "Requesting exactly the available space should succeed");
    }

    #[test]
    fn test_ensure_enough_space_one_over_available() {
        let result = ensure_enough_space(1_000_001, 1_000_000);
        assert!(result.is_err(), "Requesting one byte more than available should fail");
    }

    #[test]
    fn test_ensure_enough_space_nothing_available() {
        assert!(ensure_enough_space(0, 0).is_ok());
        assert!(ensure_enough_space(1, 0).is_err());
    }

    #[test]
    fn test_normalize_extended_prefix_unc_path() {
        let result = normalize_extended_prefix(r"\\?\UNC\192.168.1.107\NAS\DATA");
        assert_eq!(result, r"\\192.168.1.107\nas\data");
    }

    #[test]
    fn test_normalize_extended_prefix_local_drive() {
        let result = normalize_extended_prefix(r"\\?\C:\Users\Documents");
        assert_eq!(result, r"c:\users\documents");
    }

    #[test]
    fn test_normalize_extended_prefix_plain_drive() {
        let result = normalize_extended_prefix(r"C:\Users\Documents");
        assert_eq!(result, r"c:\users\documents");
    }

    #[test]
    fn test_normalize_extended_prefix_plain_unc() {
        let result = normalize_extended_prefix(r"\\server\share\path");
        assert_eq!(result, r"\\server\share\path");
    }

    #[test]
    fn test_normalize_extended_prefix_case_insensitive() {
        let result = normalize_extended_prefix(r"\\?\UNC\Server\Share\Path");
        assert_eq!(result, r"\\server\share\path");
    }

    #[test]
    fn test_normalize_extended_prefix_empty() {
        let result = normalize_extended_prefix("");
        assert_eq!(result, "");
    }

    #[test]
    fn test_normalize_destination_local_drive_strips_prefix() {
        let canonical = PathBuf::from(r"\\?\C:\Users\Documents");
        let original = PathBuf::from(r"C:\Users\Documents");
        let result = normalize_destination(&canonical, &original);
        assert_eq!(result, PathBuf::from(r"C:\Users\Documents"));
    }

    #[test]
    fn test_normalize_destination_plain_path_unchanged() {
        let canonical = PathBuf::from(r"C:\Users\Documents");
        let original = PathBuf::from(r"C:\Users\Documents");
        let result = normalize_destination(&canonical, &original);
        assert_eq!(result, PathBuf::from(r"C:\Users\Documents"));
    }

    #[test]
    fn test_normalize_destination_unc_without_drive_mapping() {
        // When no drive mapping exists, should at least convert \\?\UNC\ to \\
        let canonical = PathBuf::from(r"\\?\UNC\unknown.server\share\path");
        let original = PathBuf::from(r"\\unknown.server\share\path");
        let result = normalize_destination(&canonical, &original);
        assert_eq!(result, PathBuf::from(r"\\unknown.server\share\path"));
    }

    #[test]
    fn test_normalize_destination_unc_no_drive_letter_in_original() {
        // Original path is already UNC, no drive letter to resolve
        let canonical = PathBuf::from(r"\\?\UNC\server\share\data");
        let original = PathBuf::from(r"\\server\share\data");
        let result = normalize_destination(&canonical, &original);
        // No drive letter in original, so can't resolve back, but \\?\UNC\ is fixed
        assert_eq!(result, PathBuf::from(r"\\server\share\data"));
    }

    #[test]
    fn test_replace_unc_root_with_drive() {
        let result = replace_unc_root_with_drive(r"\\192.168.1.107\NAS\DATA", r"\\192.168.1.107\NAS", 'Z');
        assert_eq!(result, Some(PathBuf::from(r"Z:\DATA")));
    }

    #[test]
    fn test_replace_unc_root_with_drive_case_insensitive() {
        let result = replace_unc_root_with_drive(r"\\SERVER\Share\Data", r"\\server\SHARE", 'Z');
        assert_eq!(result, Some(PathBuf::from(r"Z:\Data")));
    }

    #[test]
    fn test_replace_unc_root_with_drive_root_only() {
        let result = replace_unc_root_with_drive(r"\\server\share", r"\\server\share", 'Z');
        assert_eq!(result, Some(PathBuf::from("Z:")));
    }

    #[test]
    fn test_replace_unc_root_with_drive_no_match() {
        assert_eq!(
            replace_unc_root_with_drive(r"\\other\share\data", r"\\server\share", 'Z'),
            None
        );
        assert_eq!(replace_unc_root_with_drive(r"\\server", r"\\server\share", 'Z'), None);
    }

    #[test]
    fn test_replace_unc_root_with_drive_lowercase_changes_byte_length() {
        // "Ⱥ" is 2 bytes but lowercases to the 3-byte "ⱥ",
        // so slicing must follow character boundaries rather than the lowercased root byte length.
        let result = replace_unc_root_with_drive(r"\\nas\ⱥȺ\dir", r"\\NAS\ȺȺ", 'Z');
        assert_eq!(result, Some(PathBuf::from(r"Z:\dir")));

        let result = replace_unc_root_with_drive(r"\\nas\ȺȺ", r"\\nas\Ⱥ", 'Z');
        assert_eq!(result, Some(PathBuf::from("Z:Ⱥ")));
    }

    #[test]
    #[cfg(windows)]
    fn test_filter_files_unc_destination_matches_drive_letter_source() {
        // Simulates what happens after normalize_destination resolves back to Z:
        let destination = PathBuf::from(r"Z:\DATA");
        let files = vec![
            make_file("file1.txt", r"Z:\DATA\file1.txt", 100),
            make_file("file2.txt", r"C:\source\file2.txt", 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(
            result.already_at_destination, 1,
            "file1 should be detected as already at destination"
        );
        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, r"C:\source\file2.txt");
        assert!(result.skipped_files.is_empty(), "no files should be skipped");
    }

    #[test]
    #[cfg(windows)]
    fn test_filter_files_extended_unc_prefix_handled() {
        // Even if somehow \\?\UNC\ path reaches filter_files, the normalization handles it
        let destination = PathBuf::from(r"\\?\UNC\192.168.1.107\NAS\DATA");
        let files = vec![
            make_file("file1.txt", r"\\192.168.1.107\NAS\DATA\file1.txt", 100),
            make_file("file2.txt", r"C:\source\file2.txt", 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(
            result.already_at_destination, 1,
            "file1 should match after \\\\?\\UNC\\ is normalized to \\\\"
        );
        assert_eq!(result.files_to_move.len(), 1);
        assert_eq!(result.files_to_move[0].full_path, r"C:\source\file2.txt");
    }

    #[test]
    #[cfg(windows)]
    fn test_filter_files_extended_prefix_on_both_sides() {
        let destination = PathBuf::from(r"\\?\C:\dest");
        let files = vec![
            make_file("file1.txt", r"\\?\C:\dest\file1.txt", 100),
            make_file("file2.txt", r"C:\dest\file2.txt", 200),
        ];

        let result = filter_files(&files, &destination, false);

        assert_eq!(
            result.already_at_destination, 2,
            "both files should match after prefix normalization"
        );
        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_filter_files_same_file_different_path_form_detected_as_already_at_dest() {
        // Use real filesystem so is_same_file can canonicalize
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest = temp_dir.path().join("dest");
        fs::create_dir(&dest).expect("failed to create dest dir");
        let file_path = dest.join("report.txt");
        fs::write(&file_path, "hello").expect("failed to write file");

        // Canonicalize the destination (adds \\?\ prefix on Windows)
        let canonical_dest = dest.canonicalize().expect("failed to canonicalize");

        // File entry uses the plain path, destination uses the canonical form.
        // The string comparison will fail, but is_same_file should catch it.
        let files = vec![make_file("report.txt", &file_path.to_string_lossy(), 5)];

        let result = filter_files(&files, &canonical_dest, false);

        assert_eq!(
            result.already_at_destination, 1,
            "same file via different path form should be 'already at destination'"
        );
        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert!(
            result.skipped_files.is_empty(),
            "same file should NOT appear in skipped list"
        );
    }

    #[test]
    fn test_filter_files_same_name_different_file_is_skipped() {
        // Use real filesystem so is_same_file can canonicalize
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest = temp_dir.path().join("dest");
        let source = temp_dir.path().join("source");
        fs::create_dir(&dest).expect("failed to create dest dir");
        fs::create_dir(&source).expect("failed to create source dir");

        // Two DIFFERENT files with the same name
        fs::write(dest.join("report.txt"), "destination version").expect("failed to write dest file");
        let source_file = source.join("report.txt");
        fs::write(&source_file, "source version").expect("failed to write source file");

        let files = vec![make_file("report.txt", &source_file.to_string_lossy(), 14)];

        let result = filter_files(&files, &dest, false);

        assert_eq!(
            result.already_at_destination, 0,
            "different file with same name should NOT be 'already at destination'"
        );
        assert_eq!(result.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(
            result.skipped_files.len(),
            1,
            "different file with same name should be skipped"
        );
        assert!(matches!(
            result.skipped_files[0].reason,
            SkipReason::ExistsAtDestination
        ));
    }

    #[test]
    fn test_filter_files_same_file_not_moved_even_with_force() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest = temp_dir.path().join("dest");
        fs::create_dir(&dest).expect("failed to create dest dir");
        let file_path = dest.join("data.bin");
        fs::write(&file_path, "important data").expect("failed to write file");

        let canonical_dest = dest.canonicalize().expect("failed to canonicalize");
        let files = vec![make_file("data.bin", &file_path.to_string_lossy(), 14)];

        // Even with force=true, same file should be detected and not moved
        let result = filter_files(&files, &canonical_dest, true);

        assert_eq!(
            result.already_at_destination, 1,
            "same file should be 'already at destination' even with force"
        );
        assert!(
            result.files_to_move.is_empty(),
            "same file must never be added to files_to_move (risk of data loss)"
        );
    }

    #[test]
    fn windows_style_paths_have_a_drive_or_a_share() {
        assert!(is_windows_style_path(r"\\server\share\a.txt"));
        assert!(is_windows_style_path(r"C:\folder\a.txt"));
        assert!(!is_windows_style_path("/unix/folder/a.txt"));
    }
}

#[cfg(all(test, unix))]
mod test_case_sensitive_planning {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn case_sensitive_filter_preserves_case_distinct_unix_names() {
        let destination = PathBuf::from("/tmp/dest");
        let files = vec![
            FileEntry::new(1, "Foo.txt".into(), "/tmp/src/Foo.txt".into(), false),
            FileEntry::new(1, "foo.txt".into(), "/tmp/src/foo.txt".into(), false),
            FileEntry::new(1, "other.txt".into(), "/tmp/DEST/other.txt".into(), false),
        ];

        let sensitive = filter_files_with_case_sensitivity(&files, &destination, false, true);
        assert_eq!(sensitive.files_to_move.len(), 3);
        assert_eq!(sensitive.already_at_destination, 0);
        assert!(sensitive.skipped_files.is_empty());

        let insensitive = filter_files_with_case_sensitivity(&files, &destination, false, false);
        assert_eq!(insensitive.files_to_move.len(), 1);
        assert_eq!(insensitive.already_at_destination, 1);
        assert_eq!(insensitive.skipped_files.len(), 1);
    }
}

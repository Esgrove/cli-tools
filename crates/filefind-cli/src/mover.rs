//! File move operations for search results.
//!
//! Handles moving matched files to a destination directory with progress reporting,
//! disk space verification, and graceful Ctrl+C abort handling.
//!
//! Move strategy:
//! 1. Try `std::fs::rename` first (atomic, instant on same filesystem)
//! 2. Fall back to copy+delete for cross-device moves (internal → network drives)
//! 3. Verify file size after copy before deleting original

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(not(windows))]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use cli_tools_common::{file_reference, format_size, print_error, print_green, print_yellow, try_available_disk_space};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};
use filefind_common::IndexScope;
use filefind_common::database::Database;
#[cfg(windows)]
use filefind_common::get_volume_prefix;
use filefind_common::types::FileEntry;
use filefind_common::{extract_drive_letter, get_unc_for_drive, strip_prefix_ignore_case};

mod transfer;

use transfer::{MoveError, move_single_file};
#[cfg(test)]
use transfer::{is_cross_device_error, move_by_verified_copy};

/// Size of the buffer used for chunked file copying (256 KB).
const COPY_BUFFER_SIZE: usize = 256 * 1024;

/// A file candidate to move, keeping its stored index key separate from its filesystem path.
#[derive(Debug, Clone)]
pub struct MoveCandidate {
    /// Database entry whose `full_path` stays the immutable stored index key.
    pub entry: FileEntry,
    /// Filesystem path used to access and move the source file.
    pub source_path: PathBuf,
    /// Path formatted for user output and skip reports.
    pub display_path: String,
}

/// Resolved stored database key and index-scope status for a move destination.
struct DestinationTarget {
    /// Stored database path key for the destination.
    key: String,
    /// Whether the destination stays within the configured index scope.
    in_scope: bool,
}

/// Temporary backup directory holding an overwritten destination until reconciliation succeeds.
struct DestinationBackup {
    /// Sibling temporary directory keeping the backed-up destination isolated.
    directory: tempfile::TempDir,
    /// Full path of the backed-up entry inside `directory`.
    backup_path: PathBuf,
}

/// A file that was skipped during the move, with the reason.
struct SkippedFile {
    /// Full path of the skipped file.
    path: String,
    /// Why the file was skipped.
    reason: SkipReason,
}

/// Result of filtering files before a move operation.
struct FilterResult<'a, T> {
    /// Files that need to be moved.
    files_to_move: Vec<&'a T>,
    /// Number of files already located in the destination directory.
    already_at_destination: u64,
    /// Files that were skipped because they could not be moved.
    skipped_files: Vec<SkippedFile>,
}

/// Bundles the parameters needed to execute a batch of file moves.
struct MoveContext<'a> {
    /// Canonical destination directory.
    destination: &'a Path,
    /// Whether to overwrite existing files at the destination.
    force_overwrite: bool,
    /// Database to update after each successful move.
    database: &'a Database,
    /// Flag set by the Ctrl+C handler to request graceful abort.
    abort_flag: &'a AtomicBool,
    /// Cross-tool lock store, so files another cli-tools process is working on are skipped.
    lock_store: Option<&'a ActiveLockStore>,
    /// Optional mapping from UNC prefix to mapped drive letter for reverse-mapping stored keys.
    path_mappings: Option<&'a HashMap<String, String>>,
    /// Shared root and exclusion policy deciding whether moved destinations stay indexed.
    index_scope: &'a IndexScope,
}

/// Summary of a completed move operation.
struct MoveSummary {
    /// Number of files successfully moved.
    moved: u64,
    /// Number of files that were already in the destination directory.
    already_at_destination: u64,
    /// Files that were skipped because they could not be moved.
    skipped_files: Vec<SkippedFile>,
    /// Number of files that failed to move.
    failed: u64,
    /// Total size (in bytes) of all successfully moved files.
    ///
    /// This counts the logical file size regardless of whether the move was an instant same-device rename
    /// or a cross-device copy.
    total_size_moved: u64,
    /// Whether the operation was aborted by Ctrl+C.
    aborted: bool,
}

/// Reason a file was skipped during the move operation.
#[derive(Debug)]
enum SkipReason {
    /// Another search result has the same filename (duplicate).
    DuplicateName,
    /// A file with the same name already exists at the destination (no --force).
    ExistsAtDestination,
    /// Another cli-tools process holds a lock on the file, named by the tool holding it.
    LockedByOtherTool(String),
}

impl MoveCandidate {
    /// Build a move candidate from a database entry and its mapped display path.
    ///
    /// Keeps `entry.full_path` untouched as the stored index key
    /// while using `display_path` for filesystem access when the mapped path differs and exists on disk.
    #[must_use]
    pub fn from_mapped(entry: FileEntry, display_path: String) -> Self {
        let source_path = if display_path != entry.full_path && fs::symlink_metadata(&display_path).is_ok() {
            PathBuf::from(&display_path)
        } else {
            PathBuf::from(&entry.full_path)
        };
        Self {
            entry,
            source_path,
            display_path,
        }
    }
}

impl MoveSummary {
    /// Get the total number of skipped files (excludes already-at-destination).
    const fn skipped_count(&self) -> usize {
        self.skipped_files.len()
    }
}

/// Move matching files to the specified destination directory.
///
/// Shows a confirmation prompt with the total size before proceeding.
/// Filters out directories and files already within the destination tree,
/// checks disk space, and moves files with a progress bar.
/// Handles Ctrl+C gracefully by finishing the current file before stopping.
/// Updates the database after each successful move.
///
/// When `force_overwrite` is true, existing files at the destination will be overwritten.
/// Otherwise they are skipped and listed at the end.
///
/// # Ctrl+C handler
///
/// This function registers a global `ctrlc` handler via [`ctrlc::set_handler`].
/// That function can only be called **once** per process.
/// If another handler has already been registered (or if this function is called a second time),
/// the registration will fail and an error is returned.
///
/// # Errors
/// Returns an error if the destination directory cannot be created or accessed.
pub fn move_files(
    candidates: &[MoveCandidate],
    destination: &Path,
    database: &Database,
    force_overwrite: bool,
    path_mappings: &HashMap<String, String>,
    index_scope: &IndexScope,
) -> Result<()> {
    if candidates.is_empty() {
        println!("{}", "No files found to move.".yellow());
        return Ok(());
    }

    // Ensure destination directory exists
    if !destination.exists() {
        fs::create_dir_all(destination)
            .with_context(|| format!("Failed to create destination directory: {}", destination.display()))?;
        println!("Created destination directory: {}", destination.display());
    } else if !destination.is_dir() {
        bail!(
            "Destination path exists but is not a directory: {}",
            destination.display()
        );
    }

    // Canonicalize destination for reliable path comparison,
    // then normalize back to drive-letter form so comparisons match database paths.
    let original_destination = destination;
    let destination = destination
        .canonicalize()
        .with_context(|| format!("Failed to resolve destination path: {}", destination.display()))?;
    let destination = normalize_destination(&destination, original_destination);

    // Filter out files already in the destination directory and detect name conflicts
    let filter_result = filter_candidates(candidates, &destination, force_overwrite);

    if filter_result.files_to_move.is_empty() {
        if filter_result.already_at_destination > 0 {
            println!(
                "{}",
                format!("{} files already in destination", filter_result.already_at_destination).yellow()
            );
        }
        if filter_result.skipped_files.is_empty() && filter_result.already_at_destination == 0 {
            println!("{}", "No files to move.".yellow());
        } else if !filter_result.skipped_files.is_empty() {
            println!("{}", "No files to move after filtering.".yellow());
            print_skipped_files(&filter_result.skipped_files);
        }
        return Ok(());
    }

    // Calculate total size of all files (for progress bar) and the subset
    // that will actually require disk space (cross-device copies only).
    let total_size: u64 = filter_result
        .files_to_move
        .iter()
        .map(|candidate| candidate_live_size(candidate))
        .sum();
    let required_space = cross_device_candidate_size(&filter_result.files_to_move, &destination);

    // Only check disk space for files that need a cross-device copy.
    // Same-device moves use fs::rename which is instant and free.
    if required_space > 0 {
        check_disk_space(&destination, required_space)?;
    }

    // Print move plan and ask for confirmation
    print_move_plan(
        filter_result.files_to_move.len(),
        &destination,
        total_size,
        filter_result.already_at_destination,
        &filter_result.skipped_files,
        force_overwrite,
    );

    if !prompt_confirmation()? {
        println!("{}", "Move cancelled.".yellow());
        return Ok(());
    }

    // Set up Ctrl+C handler (can only be called once per process)
    let abort_flag = Arc::new(AtomicBool::new(false));
    let abort_flag_handler = Arc::clone(&abort_flag);
    ctrlc::set_handler(move || {
        if abort_flag_handler.load(Ordering::SeqCst) {
            // Second Ctrl+C: hard exit
            eprintln!("\nForce quitting...");
            #[expect(
                clippy::exit,
                reason = "second Ctrl+C force-quits and the handler cannot return an error"
            )]
            std::process::exit(1);
        }
        abort_flag_handler.store(true, Ordering::SeqCst);
        eprintln!(
            "\n{}",
            "Aborting after current file completes... (press Ctrl+C again to force quit)"
                .yellow()
                .bold()
        );
    })
    .context("Failed to set Ctrl+C handler (it may already be registered)")?;

    let lock_store = ActiveLockStore::open_default_optional("filefind")?;
    let context = MoveContext {
        destination: &destination,
        force_overwrite,
        database,
        abort_flag: &abort_flag,
        lock_store: lock_store.as_ref(),
        path_mappings: Some(path_mappings),
        index_scope,
    };

    // Execute the moves with progress
    let summary = execute_candidate_moves(
        &filter_result.files_to_move,
        total_size,
        filter_result.already_at_destination,
        filter_result.skipped_files,
        &context,
    );

    // Print final summary
    print_summary(&summary);

    Ok(())
}

/// Return the current on-disk byte length of `candidate`, falling back to its indexed size if metadata is unavailable.
fn candidate_live_size(candidate: &MoveCandidate) -> u64 {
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
fn cross_device_candidate_size(candidates: &[&MoveCandidate], destination: &Path) -> u64 {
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
fn cross_device_candidate_size(candidates: &[&MoveCandidate], destination: &Path) -> u64 {
    let destination_device = fs::metadata(destination).ok().map(|metadata| metadata.dev());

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
fn filter_candidates<'a>(
    candidates: &'a [MoveCandidate],
    destination: &Path,
    force_overwrite: bool,
) -> FilterResult<'a, MoveCandidate> {
    let case_sensitive = destination_is_case_sensitive(destination);
    filter_candidates_with_case_sensitivity(candidates, destination, force_overwrite, case_sensitive)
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

/// Filter files to determine which ones need to be moved.
///
/// Removes files already in the destination directory or its subdirectories
/// and handles duplicate filenames by keeping only the first occurrence.
/// When `force_overwrite` is false, also skips files whose name already exists at the destination.
#[cfg(test)]
fn filter_files<'a>(files: &'a [FileEntry], destination: &Path, force_overwrite: bool) -> FilterResult<'a, FileEntry> {
    let case_sensitive = destination_is_case_sensitive(destination);
    filter_files_with_case_sensitivity(files, destination, force_overwrite, case_sensitive)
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
    cli_tools_common::directory_is_case_sensitive(destination).unwrap_or(cfg!(target_os = "linux"))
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

/// Print the move plan before executing.
fn print_move_plan(
    file_count: usize,
    destination: &Path,
    total_size: u64,
    already_at_destination: u64,
    skipped_files: &[SkippedFile],
    force_overwrite: bool,
) {
    println!(
        "\n{} {} ({}) → {}",
        "Moving".bold(),
        format!("{file_count} files").cyan(),
        format_size(total_size).cyan(),
        destination.display().to_string().green()
    );

    if already_at_destination > 0 {
        println!(
            "  {} already in destination",
            format!("{already_at_destination} files").dimmed(),
        );
    }

    if !skipped_files.is_empty() {
        println!(
            "{} {}",
            "Skipping".bold(),
            format!("{} files", skipped_files.len()).yellow(),
        );
    }

    if force_overwrite {
        println!(
            "{}",
            "Force mode: existing files at destination will be overwritten"
                .yellow()
                .bold()
        );
    }
}

/// Ask the user for confirmation before proceeding with the move.
///
/// Returns true if the user confirms, false otherwise.
fn prompt_confirmation() -> Result<bool> {
    eprint!("\n{} ", "Proceed with move? [y/N]".bold());
    io::stderr().flush().context("Failed to flush stderr")?;

    let mut input = String::new();
    io::stdin().read_line(&mut input).context("Failed to read user input")?;

    let trimmed = input.trim().to_lowercase();
    Ok(trimmed == "y" || trimmed == "yes")
}

/// Check if there is enough disk space at the destination.
///
/// # Errors
/// Returns an error if the space cannot be determined or is insufficient.
fn check_disk_space(destination: &Path, required_bytes: u64) -> Result<()> {
    let available = try_available_disk_space(destination)?;
    ensure_enough_space(required_bytes, available)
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

/// Execute the file moves with progress reporting and abort handling.
///
/// Updates the database after each successful move.
/// A file whose lock cannot be checked stays where it is and counts as failed.
fn execute_candidate_moves(
    candidates: &[&MoveCandidate],
    total_size: u64,
    already_at_destination: u64,
    skipped_files: Vec<SkippedFile>,
    context: &MoveContext<'_>,
) -> MoveSummary {
    let progress_bar = ProgressBar::new(total_size);
    // Unit tests run in a terminal, where a visible bar would mix into the test output
    if cfg!(test) {
        progress_bar.set_draw_target(ProgressDrawTarget::hidden());
    }
    progress_bar.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta}) {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("█▓░"),
    );

    let mut summary = MoveSummary {
        moved: 0,
        already_at_destination,
        skipped_files,
        failed: 0,
        total_size_moved: 0,
        aborted: false,
    };

    for (index, candidate) in candidates.iter().enumerate() {
        // Check abort flag before starting next file
        if context.abort_flag.load(Ordering::SeqCst) {
            summary.aborted = true;
            progress_bar.abandon_with_message("Aborted by user");
            break;
        }

        let file_name = candidate.source_path.file_name().unwrap_or_default().to_string_lossy();

        progress_bar.set_message(format!("[{}/{}] {file_name}", index + 1, candidates.len()));

        let dest_path = context.destination.join(&*file_name);
        let source_path = candidate.source_path.as_path();

        let candidate_size = candidate_live_size(candidate);

        let _lock_guard = match context
            .lock_store
            .map(|store| store.try_acquire(&[source_path.to_path_buf(), dest_path.clone()], "move"))
        {
            Some(Ok(AcquireOutcome::Acquired(guard))) => Some(guard),
            Some(Ok(AcquireOutcome::AlreadyLocked(holder))) => {
                summary.skipped_files.push(SkippedFile {
                    path: candidate.display_path.clone(),
                    reason: SkipReason::LockedByOtherTool(holder.tool),
                });
                progress_bar.inc(candidate_size);
                continue;
            }
            Some(Err(error)) => {
                summary.failed += 1;
                progress_bar.suspend(|| {
                    print_error!(
                        "Skipping {} because active lock could not be acquired: {error}",
                        candidate.display_path
                    );
                });
                progress_bar.inc(candidate_size);
                continue;
            }
            None => None,
        };

        match move_indexed_file(
            &candidate.entry,
            source_path,
            &dest_path,
            &file_name,
            &progress_bar,
            context,
        ) {
            Ok(moved_size) => {
                summary.moved += 1;
                summary.total_size_moved += moved_size;
            }
            Err(MoveError::Aborted) => {
                summary.aborted = true;
                progress_bar.abandon_with_message("Aborted by user");
                break;
            }
            Err(MoveError::Failed(error)) => {
                summary.failed += 1;
                progress_bar.suspend(|| {
                    print_error!("Failed to move {}: {error}", candidate.display_path);
                });
                // Advance progress bar past this file so totals stay correct
                progress_bar.inc(candidate_size);
            }
        }
    }

    if !summary.aborted {
        progress_bar.finish_with_message("Done");
    }

    summary
}

/// Test adapter that runs `execute_candidate_moves` over raw `FileEntry` references.
#[cfg(test)]
fn execute_moves(
    files: &[&FileEntry],
    total_size: u64,
    already_at_destination: u64,
    skipped_files: Vec<SkippedFile>,
    context: &MoveContext<'_>,
) -> MoveSummary {
    let candidates: Vec<MoveCandidate> = files
        .iter()
        .map(|entry| MoveCandidate {
            entry: (*entry).clone(),
            source_path: PathBuf::from(&entry.full_path),
            display_path: entry.full_path.clone(),
        })
        .collect();
    let candidate_refs: Vec<&MoveCandidate> = candidates.iter().collect();
    execute_candidate_moves(
        &candidate_refs,
        total_size,
        already_at_destination,
        skipped_files,
        context,
    )
}

/// Restore a previously backed-up destination file if a replacement move fails.
fn restore_destination_backup(backup: Option<DestinationBackup>, destination: &Path) -> Result<()> {
    if let Some(backup) = backup {
        if fs::symlink_metadata(destination).is_ok() {
            let preserved = backup.directory.keep();
            return Err(anyhow::anyhow!(
                "Could not restore {} because another file appeared. Original destination is preserved at {}",
                destination.display(),
                preserved.display()
            ));
        }
        if let Err(error) = fs::rename(&backup.backup_path, destination) {
            let preserved = backup.directory.keep();
            return Err(anyhow::anyhow!(
                "Could not restore {}: {}. Original destination is preserved at {}",
                destination.display(),
                error,
                preserved.display()
            ));
        }
    }
    Ok(())
}

/// Compute the BLAKE3 hash of the file at `path`.
fn hash_file(path: &Path) -> Result<blake3::Hash> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; COPY_BUFFER_SIZE];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let chunk = buffer
            .get(..count)
            .context("Read returned more bytes than the hash buffer")?;
        hasher.update(chunk);
    }
    Ok(hasher.finalize())
}

/// Return whether `source` and `destination` have identical byte lengths and BLAKE3 hashes.
fn files_have_same_contents(source: &Path, destination: &Path) -> Result<bool> {
    if fs::metadata(source)?.len() != fs::metadata(destination)?.len() {
        return Ok(false);
    }
    Ok(hash_file(source)? == hash_file(destination)?)
}

/// Remove a duplicate source file whose bytes match the destination and reconcile the index.
///
/// When `target.in_scope` is false, the source row is deleted from the index
/// without retaining an out-of-scope destination path.
fn deduplicate_identical_file(
    file: &FileEntry,
    source: &Path,
    target: &DestinationTarget,
    file_name: &str,
    source_size: u64,
    progress_bar: &ProgressBar,
    database: &Database,
) -> Result<u64, MoveError> {
    let parent = source
        .parent()
        .ok_or_else(|| MoveError::Failed(anyhow::anyhow!("Source has no parent directory")))?;
    let backup = tempfile::Builder::new()
        .prefix(".filefind-source-")
        .tempdir_in(parent)
        .map_err(|error| MoveError::Failed(error.into()))?;
    let staged_source = backup.path().join(file_name);
    fs::rename(source, &staged_source).map_err(|error| MoveError::Failed(error.into()))?;

    let reconciliation = if target.in_scope {
        database.reconcile_identical_file(&file.full_path, &target.key, file_name)
    } else {
        database.delete_file_by_path(&file.full_path)
    }
    .and_then(|updated| Ok(updated || index_holds_move(target, database)?));

    match reconciliation {
        Ok(true) => {
            if let Err(error) = fs::remove_file(&staged_source) {
                let preserved = backup.keep();
                print_yellow!(
                    "Duplicate source was indexed as removed but remains at {}: {}",
                    preserved.display(),
                    error
                );
            }
            progress_bar.inc(source_size);
            Ok(source_size)
        }
        result => {
            let error = match result {
                Ok(false) => anyhow::anyhow!("Source path was absent from the index: {}", file.full_path),
                Err(error) => error,
                Ok(true) => return Ok(source_size),
            };
            if fs::symlink_metadata(source).is_ok() || fs::rename(&staged_source, source).is_err() {
                let preserved = backup.keep();
                return Err(MoveError::Failed(anyhow::anyhow!(
                    "Could not reconcile identical file: {error}. Source is preserved at {}",
                    preserved.display()
                )));
            }
            Err(MoveError::Failed(error))
        }
    }
}

/// Fail the move when `destination` appeared on disk after planning and overwrite is disabled.
fn reject_unexpected_destination(destination: &Path, force_overwrite: bool) -> Result<(), MoveError> {
    if fs::symlink_metadata(destination).is_ok() && !force_overwrite {
        return Err(MoveError::Failed(anyhow::anyhow!(
            "Destination appeared after filtering: {}",
            destination.display()
        )));
    }
    Ok(())
}

/// Resolve the database key for a moved destination, reversing mapped drive letters to UNC prefixes.
fn resolve_stored_destination_key(destination: &Path, path_mappings: Option<&HashMap<String, String>>) -> String {
    let destination_str = destination.to_string_lossy();
    let Some(mappings) = path_mappings else {
        return destination_str.into_owned();
    };
    let Some(drive) = extract_drive_letter(destination) else {
        return destination_str.into_owned();
    };

    for (unc_prefix, mapped_drive) in mappings {
        let mapped_char = mapped_drive
            .chars()
            .next()
            .map(|character| character.to_ascii_uppercase());
        if mapped_char == Some(drive) {
            let remainder = destination_str.get(2..).unwrap_or_default();
            let normalized_unc = unc_prefix.trim_end_matches('\\');
            if remainder.is_empty() || remainder == "\\" {
                return normalized_unc.to_string();
            }
            return format!("{normalized_unc}{remainder}");
        }
    }

    destination_str.into_owned()
}

/// Move one indexed file to `destination` and reconcile or remove its database entry.
///
/// Returns the live on-disk byte size moved.
fn move_indexed_file(
    file: &FileEntry,
    source: &Path,
    destination: &Path,
    file_name: &str,
    progress_bar: &ProgressBar,
    context: &MoveContext<'_>,
) -> Result<u64, MoveError> {
    move_indexed_file_with(
        file,
        source,
        destination,
        file_name,
        progress_bar,
        context,
        move_single_file,
    )
}

/// Resolve the database key and index-scope status for `destination`.
fn resolve_destination_target(destination: &Path, context: &MoveContext<'_>) -> Result<DestinationTarget, MoveError> {
    let key = resolve_stored_destination_key(destination, context.path_mappings);
    let volume = context.database.get_volume_for_path(&key).map_err(MoveError::Failed)?;
    let in_scope = context
        .index_scope
        .is_included(&key, volume.as_ref().map(|entry| entry.mount_point.as_str()));
    Ok(DestinationTarget { key, in_scope })
}

/// Reconcile a moved file in `database`, or remove the source entry when `target` is outside scope.
///
/// Returns false when the source entry is missing.
fn reconcile_moved_entry(
    file: &FileEntry,
    destination: &Path,
    file_name: &str,
    target: &DestinationTarget,
    overwrite_existing: bool,
    database: &Database,
) -> Result<bool> {
    if !target.in_scope {
        return database.delete_file_by_path(&file.full_path);
    }

    // A rename keeps the file reference and a copy gets a new one,
    // so the moved file takes the reference it has at the destination when that volume stores references.
    let reference = if matches!(database.is_on_ntfs_volume(&target.key), Ok(true)) {
        file_reference(destination)
    } else {
        None
    };
    database.reconcile_moved_file(&file.full_path, &target.key, file_name, overwrite_existing, reference)
}

/// Whether the index has an entry at `path`.
fn is_indexed(path: &str, database: &Database) -> Result<bool, MoveError> {
    let entry = database.get_file_by_path(path).map_err(MoveError::Failed)?;
    Ok(entry.is_some())
}

/// Whether an index that lost the source entry during a move already holds what the move leaves behind.
///
/// The daemon follows the rename on disk too, and can update the index before the mover does.
/// When the move replaced the destination file, this holds only for a source that was indexed before the move,
/// since the entry at the destination can be that of the replaced file.
/// A destination outside the indexed paths has no entry, so the missing source entry is all there is.
fn index_holds_move(target: &DestinationTarget, database: &Database) -> Result<bool> {
    Ok(!target.in_scope || database.get_file_by_path_ignoring_case(&target.key)?.is_some())
}

/// Stage an existing destination entry into a sibling temporary directory before overwriting it.
fn stage_destination_backup(
    destination: &Path,
    file_name: &str,
    parent: &Path,
) -> Result<DestinationBackup, MoveError> {
    let directory = tempfile::Builder::new()
        .prefix(".filefind-backup-")
        .tempdir_in(parent)
        .map_err(|error| MoveError::Failed(error.into()))?;
    let backup_path = directory.path().join(file_name);
    fs::rename(destination, &backup_path).map_err(|error| MoveError::Failed(error.into()))?;
    Ok(DestinationBackup { directory, backup_path })
}

/// Move one indexed file using a caller-supplied transfer function, verifying against the live on-disk size.
///
/// Destinations outside `context.index_scope` remove the source row from the index
/// rather than keeping an out-of-scope destination entry.
fn move_indexed_file_with(
    file: &FileEntry,
    source: &Path,
    destination: &Path,
    file_name: &str,
    progress_bar: &ProgressBar,
    context: &MoveContext<'_>,
    transfer: impl Fn(&Path, &Path, u64, &ProgressBar, &AtomicBool) -> Result<(), MoveError>,
) -> Result<u64, MoveError> {
    reject_unexpected_destination(destination, context.force_overwrite)?;

    let source_meta = fs::symlink_metadata(source).map_err(|error| MoveError::Failed(error.into()))?;
    if source_meta.file_type().is_dir() {
        return Err(MoveError::Failed(anyhow::anyhow!(
            "Refusing to move directory as a file: {}",
            source.display()
        )));
    }
    let source_size = source_meta.len();
    let dest_meta = fs::symlink_metadata(destination).ok();
    let target = resolve_destination_target(destination, context)?;

    if let Some(ref existing_dest_meta) = dest_meta {
        if existing_dest_meta.file_type().is_dir() {
            return Err(MoveError::Failed(anyhow::anyhow!(
                "Refusing to overwrite directory at destination: {}",
                destination.display()
            )));
        }
        if source_meta.file_type().is_symlink()
            && !existing_dest_meta.file_type().is_symlink()
            && cli_tools_common::paths_refer_to_same_file(source, destination)
        {
            return Err(MoveError::Failed(anyhow::anyhow!(
                "Refusing to move symlink {} onto its own target {}",
                source.display(),
                destination.display()
            )));
        }

        // Only deduplicate two independent regular files so a symlink pointing to the source is never left dangling.
        if context.force_overwrite
            && source_meta.file_type().is_file()
            && existing_dest_meta.file_type().is_file()
            && !cli_tools_common::paths_refer_to_same_entry(source, destination)
        {
            match files_have_same_contents(source, destination) {
                Ok(true) => {
                    return deduplicate_identical_file(
                        file,
                        source,
                        &target,
                        file_name,
                        source_size,
                        progress_bar,
                        context.database,
                    );
                }
                Ok(false) => {}
                Err(error) => return Err(MoveError::Failed(error)),
            }
        }
    }

    let source_was_indexed = is_indexed(&file.full_path, context.database)?;
    let backup = if dest_meta.is_some() {
        Some(stage_destination_backup(destination, file_name, context.destination)?)
    } else {
        None
    };

    if let Err(error) = transfer(source, destination, source_size, progress_bar, context.abort_flag) {
        if fs::symlink_metadata(destination).is_ok() {
            if let Some(backup) = backup {
                let preserved = backup.directory.keep();
                return Err(MoveError::Failed(anyhow::anyhow!(
                    "Move failed with a destination still present at {}. Original destination preserved at {}",
                    destination.display(),
                    preserved.display()
                )));
            }
        } else if let Err(restore_error) = restore_destination_backup(backup, destination) {
            return Err(MoveError::Failed(restore_error));
        }
        return Err(error);
    }

    let reconciliation = reconcile_moved_entry(
        file,
        destination,
        file_name,
        &target,
        backup.is_some(),
        context.database,
    )
    .and_then(|updated| Ok(updated || (source_was_indexed && index_holds_move(&target, context.database)?)));
    if matches!(reconciliation, Ok(true)) {
        if let Some(backup) = backup
            && let Err(error) = fs::remove_file(&backup.backup_path)
        {
            let preserved = backup.directory.keep();
            print_yellow!(
                "Moved file, but failed to remove old destination backup at {}: {}",
                preserved.display(),
                error
            );
        }
        return Ok(source_size);
    }

    let error = match reconciliation {
        Ok(false) => anyhow::anyhow!("Source path was absent from the index: {}", file.full_path),
        Err(error) => error,
        Ok(true) => return Ok(source_size),
    };
    rollback_unreconciled_move(source, destination, source_size, progress_bar, backup, error, &transfer)
}

/// Move a file back to `source` and restore any replaced destination backup when index reconciliation fails.
fn rollback_unreconciled_move(
    source: &Path,
    destination: &Path,
    size: u64,
    progress_bar: &ProgressBar,
    backup: Option<DestinationBackup>,
    reconciliation_error: anyhow::Error,
    transfer: &impl Fn(&Path, &Path, u64, &ProgressBar, &AtomicBool) -> Result<(), MoveError>,
) -> Result<u64, MoveError> {
    let rollback = if fs::symlink_metadata(source).is_ok() {
        Err(anyhow::anyhow!("Source path already exists; cannot safely roll back"))
    } else {
        transfer(
            destination,
            source,
            size,
            &ProgressBar::hidden(),
            &AtomicBool::new(false),
        )
        .map_err(|move_error| match move_error {
            MoveError::Aborted => anyhow::anyhow!("Rollback aborted"),
            MoveError::Failed(error) => error,
        })
    };
    if let Err(rollback_error) = rollback {
        let backup_location = backup.map(|backup| backup.directory.keep());
        return Err(MoveError::Failed(anyhow::anyhow!(
            "Moved {}, but index reconciliation failed: {}. Rollback failed: {}. Old destination backup: {:?}",
            destination.display(),
            reconciliation_error,
            rollback_error,
            backup_location
        )));
    }
    progress_bar.set_position(progress_bar.position().saturating_sub(size));
    if let Err(restore_error) = restore_destination_backup(backup, destination) {
        return Err(MoveError::Failed(restore_error));
    }
    Err(MoveError::Failed(reconciliation_error))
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
fn normalize_destination(canonical: &Path, original: &Path) -> std::path::PathBuf {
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

        return std::path::PathBuf::from(unc_path);
    }

    // Handle \\?\C:\path → C:\path for local drives
    if let Some(rest) = canonical_str.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest.to_string());
    }

    canonical.to_path_buf()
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

/// Print the list of skipped files grouped by reason.
fn print_skipped_files(skipped_files: &[SkippedFile]) {
    if skipped_files.is_empty() {
        return;
    }

    let duplicates: Vec<_> = skipped_files
        .iter()
        .filter(|skipped| matches!(skipped.reason, SkipReason::DuplicateName))
        .collect();

    let exists: Vec<_> = skipped_files
        .iter()
        .filter(|skipped| matches!(skipped.reason, SkipReason::ExistsAtDestination))
        .collect();

    if !duplicates.is_empty() {
        println!(
            "\n{} ({}):",
            "Duplicate filenames in results".yellow().bold(),
            duplicates.len()
        );
        for skipped in &duplicates {
            println!("  {}", skipped.path.dimmed());
        }
    }

    if !exists.is_empty() {
        println!(
            "\n{} ({}):",
            "Already exists at destination (use --force to overwrite)"
                .yellow()
                .bold(),
            exists.len()
        );
        for skipped in &exists {
            println!("  {}", skipped.path.dimmed());
        }
    }

    let locked: Vec<_> = skipped_files
        .iter()
        .filter_map(|skipped| match &skipped.reason {
            SkipReason::LockedByOtherTool(tool) => Some((skipped, tool)),
            SkipReason::DuplicateName | SkipReason::ExistsAtDestination => None,
        })
        .collect();

    if !locked.is_empty() {
        println!(
            "\n{} ({}):",
            "In use by another cli-tools process".yellow().bold(),
            locked.len()
        );
        for (skipped, tool) in &locked {
            println!("  {} ({tool})", skipped.path.dimmed());
        }
    }
}

/// Print the final summary of the move operation.
fn print_summary(summary: &MoveSummary) {
    println!();

    if summary.moved > 0 {
        print_green!(
            "Moved {} files ({})",
            summary.moved,
            format_size(summary.total_size_moved)
        );
    }

    if summary.already_at_destination > 0 {
        println!(
            "  {} already in destination",
            format!("{} files", summary.already_at_destination).dimmed(),
        );
    }

    if summary.skipped_count() > 0 {
        println!(
            "{} {} skipped",
            "⚠".yellow(),
            format!("{} files", summary.skipped_count()).yellow()
        );
        print_skipped_files(&summary.skipped_files);
    }

    if summary.failed > 0 {
        print_error!("{} files failed to move", summary.failed);
    }

    if summary.aborted {
        print_yellow!("Operation was aborted by user");
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    use tempfile::TempDir;

    use super::*;
    use crate::test_utils::{make_file, native_path};
    use filefind_common::types::{IndexedVolume, VolumeType};

    // --- cross_device_candidate_size tests ---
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

    // --- is_cross_device_error tests ---

    /// The code of a cross-device error on this platform, and the one of the other platform that means something else.
    #[test]
    fn test_is_cross_device_error_knows_the_code_of_the_platform() {
        let (cross_device, other) = if cfg!(windows) { (17, 18) } else { (18, 17) };
        assert!(is_cross_device_error(&io::Error::from_raw_os_error(cross_device)));
        assert!(!is_cross_device_error(&io::Error::from_raw_os_error(other)));
    }

    #[test]
    fn test_is_cross_device_error_other() {
        let error = io::Error::from_raw_os_error(2);
        assert!(!is_cross_device_error(&error));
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
    fn test_move_summary_skipped_count() {
        let summary = MoveSummary {
            moved: 5,
            already_at_destination: 2,
            skipped_files: vec![
                SkippedFile {
                    path: "b.txt".to_string(),
                    reason: SkipReason::DuplicateName,
                },
                SkippedFile {
                    path: "c.txt".to_string(),
                    reason: SkipReason::ExistsAtDestination,
                },
            ],
            failed: 1,
            total_size_moved: 1024,
            aborted: false,
        };

        // skipped_count only counts actual skips, not already-at-destination
        assert_eq!(summary.skipped_count(), 2);
        assert_eq!(summary.already_at_destination, 2);
    }

    #[test]
    fn test_move_summary_no_skips() {
        let summary = MoveSummary {
            moved: 3,
            already_at_destination: 1,
            skipped_files: Vec::new(),
            failed: 0,
            total_size_moved: 512,
            aborted: false,
        };

        assert_eq!(summary.skipped_count(), 0);
        assert_eq!(summary.already_at_destination, 1);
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
    fn test_move_single_file_same_device_rename() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_dir = temp_dir.path().join("source");
        let dest_dir = temp_dir.path().join("dest");
        fs::create_dir_all(&source_dir).expect("failed to create source dir");
        fs::create_dir_all(&dest_dir).expect("failed to create dest dir");

        let source_file = source_dir.join("testfile.txt");
        let content = b"hello world";
        fs::write(&source_file, content).expect("failed to write source file");

        let dest_file = dest_dir.join("testfile.txt");
        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(result.is_ok());
        assert!(!source_file.exists(), "source should be gone after rename");
        assert!(dest_file.exists(), "destination should exist");
        assert_eq!(
            fs::read_to_string(&dest_file).expect("failed to read dest"),
            "hello world"
        );
    }

    #[test]
    fn test_move_single_file_never_replaces_a_destination_that_appeared() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("source.txt");
        let dest_file = temp_dir.path().join("dest.txt");
        fs::write(&source_file, "new").expect("failed to write source file");
        fs::write(&dest_file, "appeared").expect("failed to write dest file");

        let result = move_single_file(
            &source_file,
            &dest_file,
            3,
            &ProgressBar::hidden(),
            &AtomicBool::new(false),
        );

        assert!(matches!(result, Err(MoveError::Failed(_))), "{result:?}");
        assert_eq!(fs::read_to_string(&dest_file).expect("read dest"), "appeared");
        assert_eq!(fs::read_to_string(&source_file).expect("read source"), "new");
    }

    #[test]
    fn test_move_single_file_source_not_found() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("nonexistent.txt");
        let dest_file = temp_dir.path().join("dest.txt");
        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(&source_file, &dest_file, 100, &progress_bar, &abort_flag);

        assert!(matches!(result, Err(MoveError::Failed(_))));
        assert!(!dest_file.exists(), "destination should not be created");
    }

    #[test]
    fn test_move_by_verified_copy_success() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("source.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        // Write some test data
        let content = vec![42u8; 1024];
        fs::write(&source_file, &content).expect("failed to write source");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(result.is_ok());
        assert!(dest_file.exists());
        assert!(!source_file.exists(), "source should be removed after a verified copy");
        let written = fs::read(&dest_file).expect("failed to read dest");
        assert_eq!(written.len(), content.len());
        assert_eq!(written, content);
        assert_eq!(progress_bar.position(), content.len() as u64);
    }

    #[test]
    fn test_move_by_verified_copy_size_mismatch() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("source.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        let content = b"short";
        fs::write(&source_file, content).expect("failed to write source");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        // Claim the file is 9999 bytes. The actual file is only 5 bytes
        let result = move_by_verified_copy(&source_file, &dest_file, 9999, &progress_bar, &abort_flag);

        assert!(matches!(result, Err(MoveError::Failed(_))));
        assert_eq!(fs::read(&source_file).expect("source should be preserved"), content);
    }

    #[test]
    fn test_move_by_verified_copy_abort() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("source.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        // Write enough data for several copy chunks
        let content = vec![0u8; COPY_BUFFER_SIZE * 3];
        fs::write(&source_file, &content).expect("failed to write source");

        // Set abort flag BEFORE starting, so the copy never starts
        let abort_flag = AtomicBool::new(true);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(matches!(result, Err(MoveError::Aborted)));
        assert_eq!(progress_bar.position(), 0);
        assert_eq!(fs::read(&source_file).expect("source should be preserved"), content);
    }

    #[test]
    fn test_move_by_verified_copy_cleans_up_on_abort() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest_dir = temp_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("failed to create dest dir");
        let source_file = temp_dir.path().join("source.bin");
        let dest_file = dest_dir.join("dest.bin");

        let content = vec![0u8; COPY_BUFFER_SIZE * 3];
        fs::write(&source_file, &content).expect("failed to write source");

        let abort_flag = AtomicBool::new(true);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(matches!(result, Err(MoveError::Aborted)));
        assert!(
            !dest_file.exists(),
            "partial destination file should be removed after abort"
        );
        assert_eq!(
            fs::read_dir(&dest_dir).expect("failed to read dest dir").count(),
            0,
            "no temporary copy should remain after abort"
        );
    }

    #[test]
    fn test_move_by_verified_copy_cleans_up_on_size_mismatch() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest_dir = temp_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("failed to create dest dir");
        let source_file = temp_dir.path().join("source.bin");
        let dest_file = dest_dir.join("dest.bin");

        let content = b"small file";
        fs::write(&source_file, content).expect("failed to write source");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        // Claim expected size is much larger than actual. Triggers size mismatch
        let result = move_by_verified_copy(&source_file, &dest_file, 9999, &progress_bar, &abort_flag);

        assert!(matches!(result, Err(MoveError::Failed(_))));
        assert!(
            !dest_file.exists(),
            "mismatched destination file should be removed after error"
        );
        assert_eq!(
            fs::read_dir(&dest_dir).expect("failed to read dest dir").count(),
            0,
            "no temporary copy should remain after a size mismatch"
        );
        assert_eq!(fs::read(&source_file).expect("source should be preserved"), content);
    }

    #[test]
    fn test_move_by_verified_copy_source_not_found() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("nonexistent.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(&source_file, &dest_file, 100, &progress_bar, &abort_flag);

        assert!(matches!(result, Err(MoveError::Failed(_))));
        assert!(!dest_file.exists());
    }

    #[test]
    fn test_move_by_verified_copy_empty_file() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("empty.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        fs::write(&source_file, b"").expect("failed to write empty file");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(&source_file, &dest_file, 0, &progress_bar, &abort_flag);

        assert!(result.is_ok());
        assert!(dest_file.exists());
        assert!(!source_file.exists());
        assert_eq!(fs::read(&dest_file).expect("failed to read dest").len(), 0);
    }

    #[test]
    fn test_move_by_verified_copy_large_file_multiple_chunks() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("large.bin");
        let dest_file = temp_dir.path().join("dest.bin");

        // Larger than two of the shared 1 MiB copy chunks to exercise multiple loop iterations
        let size = 2 * 1024 * 1024 + 1234;
        let mut file = File::create(&source_file).expect("failed to create source");
        let chunk = vec![0xABu8; size];
        file.write_all(&chunk).expect("failed to write source");
        drop(file);

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_by_verified_copy(&source_file, &dest_file, size as u64, &progress_bar, &abort_flag);

        assert!(result.is_ok());
        let written = fs::read(&dest_file).expect("failed to read dest");
        assert_eq!(written.len(), size);
        assert!(written.iter().all(|&byte| byte == 0xAB));
        assert_eq!(progress_bar.position(), size as u64);
    }

    #[test]
    fn test_move_single_file_preserves_content() {
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_dir = temp_dir.path().join("src");
        let dest_dir = temp_dir.path().join("dst");
        fs::create_dir_all(&source_dir).expect("failed to create dirs");
        fs::create_dir_all(&dest_dir).expect("failed to create dirs");

        let source_file = source_dir.join("binary.dat");
        // Use recognizable content pattern
        let content: Vec<u8> = (0..=255).cycle().take(4096).collect();
        fs::write(&source_file, &content).expect("failed to write source");

        let dest_file = dest_dir.join("binary.dat");
        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(result.is_ok());
        assert!(!source_file.exists());
        let moved_content = fs::read(&dest_file).expect("failed to read dest");
        assert_eq!(moved_content, content);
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

    // --- get_available_space tests ---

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

    // --- check_disk_space tests ---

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

    // --- normalize_extended_prefix tests ---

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

    // --- normalize_destination tests ---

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

    // --- filter_files with normalized paths tests ---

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

    // --- filter_files same-file fallback tests ---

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
    fn test_move_single_file_rename_recovery_dest_exists() {
        // Simulates a rename that secretly succeeded on a network drive:
        // source is gone, destination exists with the correct size.
        // The code should detect this and return Ok instead of an error.
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest_dir = temp_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("failed to create dest dir");

        let content = b"recovered file content";
        let dest_file = dest_dir.join("recovered.bin");
        fs::write(&dest_file, content).expect("failed to write dest file");

        // Source does not exist. Simulates rename having moved it
        let source_file = temp_dir.path().join("source").join("recovered.bin");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        assert!(result.is_ok(), "should recover when dest exists with correct size");
        assert!(dest_file.exists(), "destination should still exist");
        assert_eq!(
            fs::read(&dest_file).expect("failed to read dest"),
            content,
            "destination content should be intact"
        );
    }

    #[test]
    fn test_move_single_file_rename_recovery_wrong_size() {
        // Source is gone, destination exists but with wrong size.
        // The code should report an error about the size mismatch.
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let dest_dir = temp_dir.path().join("dest");
        fs::create_dir_all(&dest_dir).expect("failed to create dest dir");

        let dest_file = dest_dir.join("bad.bin");
        fs::write(&dest_file, b"short").expect("failed to write dest file");

        let source_file = temp_dir.path().join("source").join("bad.bin");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(
            &source_file,
            &dest_file,
            99999, // expected size doesn't match the 5-byte dest
            &progress_bar,
            &abort_flag,
        );

        let Err(MoveError::Failed(error)) = result else {
            panic!("expected MoveError::Failed");
        };
        let error_msg = format!("{error}");
        assert!(
            error_msg.contains("size verification failed"),
            "error should mention size verification, got: {error_msg}"
        );
    }

    #[test]
    fn test_move_single_file_file_lost() {
        // Source is gone and destination does not exist either.
        // The code should report a clear "file lost" error.
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_file = temp_dir.path().join("vanished.txt");
        let dest_file = temp_dir.path().join("dest").join("vanished.txt");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(&source_file, &dest_file, 100, &progress_bar, &abort_flag);

        let Err(MoveError::Failed(error)) = result else {
            panic!("expected MoveError::Failed");
        };
        let error_msg = format!("{error}");
        assert!(
            error_msg.contains("File lost during rename"),
            "error should mention file lost, got: {error_msg}"
        );
        assert!(
            error_msg.contains("source no longer exists"),
            "error should mention source is gone, got: {error_msg}"
        );
    }

    #[test]
    fn test_move_single_file_rename_fallback_to_copy() {
        // When rename fails with a non-cross-device error but the source still exists,
        // the code should fall through to copy+delete.
        // We simulate this by making the destination directory not exist at first
        // (so rename fails), then creating it before the copy.
        //
        // Since we can't inject code between rename and copy, we instead verify the end-to-end behavior:
        // create source in one temp dir and destination dir in another.
        // On the same filesystem rename succeeds,
        // so we make rename fail by targeting a non-existent intermediate directory,
        // then verify the source is preserved.
        let temp_dir = TempDir::new().expect("failed to create temp dir");
        let source_dir = temp_dir.path().join("src");
        fs::create_dir_all(&source_dir).expect("failed to create source dir");

        let content = b"important data that must not be lost";
        let source_file = source_dir.join("safe.bin");
        fs::write(&source_file, content).expect("failed to write source");

        // Destination parent directory does NOT exist.
        // Rename will fail with a non-cross-device error,
        // and the copy will also fail, but the source must remain intact.
        let dest_file = temp_dir.path().join("nonexistent_dir").join("safe.bin");

        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = move_single_file(
            &source_file,
            &dest_file,
            content.len() as u64,
            &progress_bar,
            &abort_flag,
        );

        // The move should fail (both rename and copy fail because dest dir doesn't exist),
        // but the critical thing is source is preserved.
        assert!(matches!(result, Err(MoveError::Failed(_))));
        assert!(
            source_file.exists(),
            "source must still exist after failed rename + failed copy fallback"
        );
        assert_eq!(
            fs::read(&source_file).expect("failed to read source"),
            content,
            "source content must be intact"
        );
    }

    fn overwrite_test_database(root: &Path) -> Database {
        let database = Database::open_in_memory().expect("open database");
        database
            .upsert_volume(&IndexedVolume {
                id: None,
                serial_number: "MOVE-TEST".into(),
                label: None,
                mount_point: root.to_string_lossy().into_owned(),
                volume_type: VolumeType::Local,
                is_online: true,
                last_scan_time: None,
                last_usn: None,
            })
            .expect("insert volume");
        database
    }

    #[test]
    fn test_execute_moves_skips_files_locked_by_another_tool() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let locked_source = source_dir.join("converting.mkv");
        let free_source = source_dir.join("free.mkv");
        fs::write(&locked_source, "locked").expect("write locked source");
        fs::write(&free_source, "free").expect("write free source");
        let database = overwrite_test_database(temp.path());
        let locked_entry = make_file("converting.mkv", &locked_source.to_string_lossy(), 6);
        let free_entry = make_file("free.mkv", &free_source.to_string_lossy(), 4);
        database.insert_file(&locked_entry).expect("index locked source");
        database.insert_file(&free_entry).expect("index free source");

        let lock_database = temp.path().join("cli-tools.db");
        let converter = ActiveLockStore::open_at(lock_database.clone(), "vconvert").expect("open converter locks");
        let AcquireOutcome::Acquired(converter_guard) = converter
            .try_acquire(std::slice::from_ref(&locked_source), "convert")
            .expect("acquire converter lock")
        else {
            panic!("the converter should get the lock");
        };
        let mover_locks = ActiveLockStore::open_at(lock_database, "filefind").expect("open mover locks");

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: Some(&mover_locks),
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let summary = execute_moves(&[&locked_entry, &free_entry], 10, 0, Vec::new(), &context);

        assert_eq!(summary.moved, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.skipped_files.len(), 1);
        assert_eq!(summary.skipped_files[0].path, locked_entry.full_path);
        assert!(
            matches!(&summary.skipped_files[0].reason, SkipReason::LockedByOtherTool(tool) if tool == "vconvert"),
            "unexpected skip reason: {:?}",
            summary.skipped_files[0].reason
        );
        assert_eq!(
            fs::read_to_string(&locked_source).expect("locked source stays"),
            "locked"
        );
        assert!(!dest_dir.join("converting.mkv").exists());
        assert!(!free_source.exists());
        assert_eq!(
            fs::read_to_string(dest_dir.join("free.mkv")).expect("free file moved"),
            "free"
        );
        assert_eq!(
            database
                .search_by_path(&locked_source.to_string_lossy(), 10)
                .expect("search locked source")
                .len(),
            1,
            "the skipped file keeps its index entry"
        );
        drop(converter_guard);
    }

    #[test]
    fn test_execute_moves_keeps_files_whose_lock_check_fails() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = source_dir.join("data.txt");
        fs::write(&source, "contents").expect("write source");
        let database = overwrite_test_database(temp.path());
        let entry = make_file("data.txt", &source.to_string_lossy(), 8);
        database.insert_file(&entry).expect("index source");
        let mover_locks = ActiveLockStore::open_at(temp.path().join("cli-tools.db"), "filefind")
            .expect("open mover locks")
            .with_injected_acquire_failure("lock database is unavailable");

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: Some(&mover_locks),
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let summary = execute_moves(&[&entry], 8, 0, Vec::new(), &context);

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.failed, 1);
        assert!(source.exists(), "a file that could not be locked must not be moved");
        assert!(!dest_dir.join("data.txt").exists());
    }

    #[test]
    fn test_execute_moves_releases_its_locks_after_moving() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = source_dir.join("data.txt");
        fs::write(&source, "contents").expect("write source");
        let database = overwrite_test_database(temp.path());
        let entry = make_file("data.txt", &source.to_string_lossy(), 8);
        database.insert_file(&entry).expect("index source");
        let mover_locks =
            ActiveLockStore::open_at(temp.path().join("cli-tools.db"), "filefind").expect("open mover locks");

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: Some(&mover_locks),
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let summary = execute_moves(&[&entry], 8, 0, Vec::new(), &context);

        assert_eq!(summary.moved, 1);
        assert!(summary.skipped_files.is_empty());
        assert!(dest_dir.join("data.txt").exists());
        assert!(
            mover_locks.list_live_locks().expect("list locks").is_empty(),
            "the move locks are released once the file is moved"
        );
    }

    #[test]
    fn test_force_overwrite_replaces_file_and_indexed_destination() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = source_dir.join("data.txt");
        let destination = dest_dir.join("data.txt");
        fs::write(&source, "new contents").expect("write source");
        fs::write(&destination, "old contents").expect("write destination");
        let database = overwrite_test_database(temp.path());
        let source_entry = make_file("data.txt", &source.to_string_lossy(), 12);
        let dest_entry = make_file("data.txt", &destination.to_string_lossy(), 12);
        database.insert_file(&source_entry).expect("index source");
        database.insert_file(&dest_entry).expect("index destination");
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        assert!(
            move_indexed_file(
                &source_entry,
                &source,
                &destination,
                "data.txt",
                &ProgressBar::hidden(),
                &context
            )
            .is_ok()
        );

        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "new contents"
        );
        assert_eq!(
            database
                .search_by_path(&source.to_string_lossy(), 10)
                .expect("search source"),
            [] as [filefind_common::FileEntry; 0]
        );
        assert_eq!(
            database
                .search_by_path(&destination.to_string_lossy(), 10)
                .expect("search destination")
                .len(),
            1
        );
        assert_eq!(fs::read_dir(&dest_dir).expect("list directory").count(), 1);
    }

    #[test]
    fn test_force_overwrite_identical_file_keeps_original_destination() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = source_dir.join("data.txt");
        let destination = dest_dir.join("data.txt");
        fs::write(&source, "same bytes").expect("write source");
        fs::write(&destination, "same bytes").expect("write destination");
        let database = overwrite_test_database(temp.path());
        let source_entry = make_file("data.txt", &source.to_string_lossy(), 10);
        let dest_entry = make_file("data.txt", &destination.to_string_lossy(), 42);
        database.insert_file(&source_entry).expect("index source");
        database.insert_file(&dest_entry).expect("index destination");
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        assert!(
            move_indexed_file(
                &source_entry,
                &source,
                &destination,
                "data.txt",
                &ProgressBar::hidden(),
                &context
            )
            .is_ok()
        );
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "same bytes"
        );
        assert_eq!(
            database
                .search_by_path(&destination.to_string_lossy(), 1)
                .expect("lookup")[0]
                .size,
            42
        );
        assert_eq!(
            database.search_by_path(&source.to_string_lossy(), 1).expect("lookup"),
            [] as [filefind_common::FileEntry; 0]
        );
    }

    #[test]
    fn test_non_force_move_does_not_replace_late_destination() {
        let temp = TempDir::new().expect("temp directory");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("destination.txt");
        fs::write(&source, "source").expect("write source");
        fs::write(&destination, "destination").expect("write destination");
        let database = overwrite_test_database(temp.path());
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: temp.path(),
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let source_entry = make_file("source.txt", &source.to_string_lossy(), 6);

        assert!(
            move_indexed_file(
                &source_entry,
                &source,
                &destination,
                "destination.txt",
                &ProgressBar::hidden(),
                &context
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&source).expect("read source"), "source");
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "destination"
        );
    }

    #[test]
    fn test_force_overwrite_missing_source_row_restores_both_files() {
        let temp = TempDir::new().expect("temp directory");
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).expect("source directory");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = source_dir.join("data.txt");
        let destination = dest_dir.join("data.txt");
        fs::write(&source, "new contents").expect("write source");
        fs::write(&destination, "old contents").expect("write destination");
        let database = overwrite_test_database(temp.path());
        database
            .insert_file(&make_file("data.txt", &destination.to_string_lossy(), 12))
            .expect("index destination");
        let source_entry = make_file("data.txt", &source.to_string_lossy(), 12);
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        assert!(
            move_indexed_file(
                &source_entry,
                &source,
                &destination,
                "data.txt",
                &ProgressBar::hidden(),
                &context
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&source).expect("read source"), "new contents");
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "old contents"
        );
        assert_eq!(
            database
                .search_by_path(&destination.to_string_lossy(), 10)
                .expect("search destination")
                .len(),
            1
        );
        assert_eq!(fs::read_dir(&dest_dir).expect("list directory").count(), 1);
    }

    #[test]
    fn test_force_overwrite_missing_source_file_preserves_destination() {
        let temp = TempDir::new().expect("temp directory");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&dest_dir).expect("destination directory");
        let source = temp.path().join("missing.txt");
        let destination = dest_dir.join("missing.txt");
        fs::write(&destination, "old contents").expect("write destination");
        let database = overwrite_test_database(temp.path());
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let source_entry = make_file("missing.txt", &source.to_string_lossy(), 12);

        assert!(
            move_indexed_file(
                &source_entry,
                &source,
                &destination,
                "missing.txt",
                &ProgressBar::hidden(),
                &context
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "old contents"
        );
        assert_eq!(fs::read_dir(&dest_dir).expect("list directory").count(), 1);
    }

    #[test]
    fn test_files_have_same_contents_compares_bytes() {
        let temp = TempDir::new().expect("temp directory");
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::write(&source, "equal").expect("source");
        fs::write(&destination, "equal").expect("destination");
        assert!(files_have_same_contents(&source, &destination).expect("compare files"));
        fs::write(&destination, "other").expect("destination update");
        assert!(!files_have_same_contents(&source, &destination).expect("compare files"));
    }

    #[test]
    fn test_restore_backup_does_not_replace_new_destination() {
        let temp = TempDir::new().expect("temp directory");
        let destination = temp.path().join("data.txt");
        let backup_dir = tempfile::Builder::new()
            .tempdir_in(temp.path())
            .expect("backup directory");
        let backup_path = backup_dir.path().join("data.txt");
        fs::write(&backup_path, "original").expect("write backup");
        fs::write(&destination, "new arrival").expect("write concurrent destination");

        let result = restore_destination_backup(
            Some(DestinationBackup {
                directory: backup_dir,
                backup_path: backup_path.clone(),
            }),
            &destination,
        );

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(&destination).expect("read destination"),
            "new arrival"
        );
        assert_eq!(
            fs::read_to_string(&backup_path).expect("read preserved backup"),
            "original"
        );
    }
}

#[cfg(test)]
#[cfg(unix)]
mod test_safe_moves_unix {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;

    use filefind_common::Database;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use indicatif::ProgressBar;
    use tempfile::TempDir;

    use super::*;

    fn test_database_for_root(root: &Path) -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume = IndexedVolume::new(
            "SAFE-MOVE-VOL".to_string(),
            root.to_string_lossy().to_string(),
            VolumeType::Local,
        );
        database.upsert_volume(&volume).unwrap();
        database
    }

    fn make_entry(volume_id: i64, path: &Path, size: u64) -> FileEntry {
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: path.file_name().unwrap().to_string_lossy().to_string(),
            full_path: path.to_string_lossy().to_string(),
            is_directory: false,
            size,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }
    }

    #[test]
    fn force_move_preserves_bytes_when_destination_symlink_points_to_source() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source = source_dir.join("movie.mkv");
        let destination = dest_dir.join("movie.mkv");
        fs::write(&source, "precious bytes").unwrap();
        symlink(&source, &destination).unwrap();

        let database = test_database_for_root(temp.path());
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        let source_entry = make_entry(volume_id, &source, 14);
        database.insert_file(&source_entry).unwrap();

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        let result = move_indexed_file(
            &source_entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_ok(), "move should succeed: {result:?}");
        assert!(fs::symlink_metadata(&source).is_err());
        let dest_meta = fs::symlink_metadata(&destination).unwrap();
        assert!(
            dest_meta.file_type().is_file(),
            "destination should be a real file, not a dangling symlink"
        );
        assert_eq!(fs::read_to_string(&destination).unwrap(), "precious bytes");
        assert!(
            database
                .get_file_by_path(&destination.to_string_lossy())
                .unwrap()
                .is_some()
        );
        assert!(database.get_file_by_path(&source.to_string_lossy()).unwrap().is_none());
    }

    #[test]
    fn force_move_refuses_when_source_symlink_points_to_destination() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let destination = dest_dir.join("movie.mkv");
        let source = source_dir.join("movie.mkv");
        fs::write(&destination, "precious bytes").unwrap();
        symlink(&destination, &source).unwrap();

        let database = test_database_for_root(temp.path());
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        let source_entry = make_entry(volume_id, &source, 14);
        let dest_entry = make_entry(volume_id, &destination, 14);
        database.insert_file(&source_entry).unwrap();
        database.insert_file(&dest_entry).unwrap();

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        let result = move_indexed_file(
            &source_entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_err(), "overwriting a symlink target must fail");
        assert!(fs::symlink_metadata(&source).unwrap().file_type().is_symlink());
        assert!(fs::symlink_metadata(&destination).unwrap().file_type().is_file());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "precious bytes");
        assert!(database.get_file_by_path(&source.to_string_lossy()).unwrap().is_some());
        assert!(
            database
                .get_file_by_path(&destination.to_string_lossy())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn non_force_move_skips_and_rejects_dangling_symlink_at_destination() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source = source_dir.join("movie.mkv");
        let destination = dest_dir.join("movie.mkv");
        fs::write(&source, "source bytes").unwrap();
        symlink(temp.path().join("missing-target"), &destination).unwrap();

        let database = test_database_for_root(temp.path());
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        let source_entry = make_entry(volume_id, &source, 12);

        let filtered = filter_files(std::slice::from_ref(&source_entry), &dest_dir, false);
        assert_eq!(filtered.files_to_move, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(filtered.skipped_files.len(), 1);
        assert!(matches!(
            filtered.skipped_files[0].reason,
            SkipReason::ExistsAtDestination
        ));

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let result = move_indexed_file(
            &source_entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "source bytes");
        assert!(fs::symlink_metadata(&destination).unwrap().file_type().is_symlink());
    }

    #[test]
    fn failed_reconciliation_restores_dangling_symlink_destination() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source = source_dir.join("movie.mkv");
        let destination = dest_dir.join("movie.mkv");
        let missing_target = temp.path().join("missing-target");
        fs::write(&source, "source bytes").unwrap();
        symlink(&missing_target, &destination).unwrap();

        let database = test_database_for_root(temp.path());
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        // Deliberately omit source_entry from the database to force reconciliation failure.
        let source_entry = make_entry(volume_id, &source, 12);

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let result = move_indexed_file(
            &source_entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "source bytes");
        assert!(fs::symlink_metadata(&destination).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&destination).unwrap(), missing_target);
    }

    #[test]
    fn force_move_deduplicates_hard_links_safely() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("destination");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source = source_dir.join("movie.mkv");
        let destination = dest_dir.join("movie.mkv");
        fs::write(&source, "hardlink bytes").unwrap();
        fs::hard_link(&source, &destination).unwrap();

        let database = test_database_for_root(temp.path());
        let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
        let source_entry = make_entry(volume_id, &source, 14);
        let dest_entry = make_entry(volume_id, &destination, 14);
        database.insert_file(&source_entry).unwrap();
        database.insert_file(&dest_entry).unwrap();

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let result = move_indexed_file(
            &source_entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_ok(), "{result:?}");
        assert!(fs::symlink_metadata(&source).is_err());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "hardlink bytes");
        assert!(database.get_file_by_path(&source.to_string_lossy()).unwrap().is_none());
        assert!(
            database
                .get_file_by_path(&destination.to_string_lossy())
                .unwrap()
                .is_some()
        );
    }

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

    #[test]
    fn mapped_destination_key_reverses_drive_mapping_and_reconciles_stored_unc_key() {
        let mut mappings = HashMap::new();
        mappings.insert(r"\\nas\share".to_string(), "X".to_string());

        assert_eq!(
            resolve_stored_destination_key(Path::new(r"X:\dest\movie.mkv"), Some(&mappings)),
            r"\\nas\share\dest\movie.mkv"
        );
        assert_eq!(
            resolve_stored_destination_key(Path::new(r"x:\dest\movie.mkv"), Some(&mappings)),
            r"\\nas\share\dest\movie.mkv"
        );
        assert_eq!(
            resolve_stored_destination_key(Path::new(r"C:\local\movie.mkv"), Some(&mappings)),
            r"C:\local\movie.mkv"
        );

        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("src");
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        let source_file = source_dir.join("movie.mkv");
        fs::write(&source_file, "nas bytes").unwrap();

        let database = Database::open_in_memory().unwrap();
        let unc_volume = IndexedVolume::new("NAS-VOL".into(), r"\\nas\share".into(), VolumeType::Network);
        let unc_volume_id = database.upsert_volume(&unc_volume).unwrap();
        let local_volume = IndexedVolume::new(
            "LOCAL-VOL".into(),
            temp.path().to_string_lossy().into_owned(),
            VolumeType::Local,
        );
        database.upsert_volume(&local_volume).unwrap();

        let stored_entry = FileEntry {
            id: None,
            volume_id: unc_volume_id,
            parent_id: None,
            name: "movie.mkv".into(),
            full_path: r"\\nas\share\src\movie.mkv".into(),
            is_directory: false,
            size: 9,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&stored_entry).unwrap();

        let candidate = MoveCandidate {
            entry: stored_entry,
            source_path: source_file.clone(),
            display_path: r"X:\src\movie.mkv".into(),
        };
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: Some(&mappings),
            index_scope: &IndexScope::default(),
        };
        let summary = execute_candidate_moves(&[&candidate], 9, 0, Vec::new(), &context);
        assert_eq!(summary.moved, 1);
        assert_eq!(summary.failed, 0);
        assert!(!source_file.exists());
        assert_eq!(fs::read_to_string(dest_dir.join("movie.mkv")).unwrap(), "nas bytes");
        assert!(
            database
                .get_file_by_path(r"\\nas\share\src\movie.mkv")
                .unwrap()
                .is_none()
        );
        assert!(
            database
                .get_file_by_path(&dest_dir.join("movie.mkv").to_string_lossy())
                .unwrap()
                .is_some()
        );
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_moved_file_reference {
    use std::sync::atomic::AtomicBool;

    use cli_tools_common::file_reference;
    use cli_tools_common::test_support::TempTree;
    use filefind_common::types::{IndexedVolume, VolumeType};

    use super::*;
    use crate::test_utils::make_file;

    /// Which entry the daemon left in the index before the mover reconciles its move.
    #[derive(Clone, Copy, Debug)]
    enum DaemonChange {
        Renamed,
        Deleted,
    }

    /// Move a video whose index entry the daemon updates between the rename on disk and the reconcile step.
    ///
    /// Returns whether the move succeeded, whether the video is at the destination, and the indexed paths.
    fn move_with_daemon_change(
        change: DaemonChange,
        identical_copy: bool,
        in_scope: bool,
    ) -> (bool, bool, Vec<PathBuf>) {
        let tree = TempTree::new();
        let source = tree.file_with("Downloads/movie.mkv", "video");
        let destination_directory = tree.dir("Movies");
        let destination = destination_directory.join("movie.mkv");
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "DAEMON-FIRST".into(),
                tree.path().to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let mut entry = make_file("movie.mkv", &source.to_string_lossy(), 5);
        entry.volume_id = volume_id;
        database.insert_file(&entry).unwrap();
        let index_scope = if in_scope {
            IndexScope::default()
        } else {
            let root = tree.join("Downloads").to_string_lossy().into_owned();
            IndexScope::new(vec![root], Vec::new(), Vec::new())
        };
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &destination_directory,
            force_overwrite: identical_copy,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &index_scope,
        };
        let apply_daemon_change = || match change {
            DaemonChange::Renamed => {
                let (from, to) = (source.to_string_lossy(), destination.to_string_lossy());
                database
                    .reconcile_moved_file(&from, &to, "movie.mkv", true, None)
                    .unwrap();
            }
            DaemonChange::Deleted => {
                database.delete_file_by_path(&source.to_string_lossy()).unwrap();
            }
        };
        if identical_copy {
            fs::copy(&source, &destination).unwrap();
            apply_daemon_change();
        }

        let result = move_indexed_file_with(
            &entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
            |from, to, size, progress_bar, abort_flag| {
                move_single_file(from, to, size, progress_bar, abort_flag)?;
                apply_daemon_change();
                Ok(())
            },
        );

        let is_moved = destination.exists() && !source.exists();
        let indexed = database.search_by_path("", 10).unwrap();
        let paths = indexed.into_iter().map(|file| PathBuf::from(file.full_path));
        let relative = |path: PathBuf| path.strip_prefix(tree.path()).unwrap().to_path_buf();
        (result.is_ok(), is_moved, paths.map(relative).collect())
    }

    #[test]
    fn a_move_the_daemon_has_indexed_first_succeeds() {
        let indexed_destination = vec![Path::new("Movies").join("movie.mkv")];
        for identical_copy in [false, true] {
            assert_eq!(
                move_with_daemon_change(DaemonChange::Renamed, identical_copy, true),
                (true, true, indexed_destination.clone()),
                "identical copy: {identical_copy}"
            );
            assert_eq!(
                move_with_daemon_change(DaemonChange::Deleted, identical_copy, false),
                (true, true, Vec::new()),
                "out of the indexed paths, identical copy: {identical_copy}"
            );
        }
    }

    #[test]
    fn a_move_whose_entry_is_gone_everywhere_is_undone() {
        assert_eq!(
            move_with_daemon_change(DaemonChange::Deleted, false, true),
            (false, false, Vec::new())
        );
    }

    #[test]
    fn moved_video_keeps_a_reference_that_a_later_journal_delete_finds() {
        let tree = TempTree::new();
        let source = tree.file(r"Downloads\movie.mkv");
        let destination_directory = tree.dir("Movies");
        let destination = destination_directory.join("movie.mkv");
        let mount_point: String = tree.path().to_string_lossy().chars().take(2).collect();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "MOVE-REFERENCE".into(),
                mount_point,
                VolumeType::Ntfs,
            ))
            .unwrap();
        let mut entry = make_file("movie.mkv", &source.to_string_lossy(), 0);
        entry.volume_id = volume_id;
        entry.mft_reference = file_reference(&source);
        database.insert_file(&entry).unwrap();
        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &destination_directory,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        let result = move_indexed_file(
            &entry,
            &source,
            &destination,
            "movie.mkv",
            &ProgressBar::hidden(),
            &context,
        );
        assert!(result.is_ok());

        let reference = file_reference(&destination).unwrap();
        let moved = database
            .get_file_by_path(&destination.to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(moved.mft_reference, Some(reference));
        assert_eq!(
            database
                .delete_files_by_mft_references(volume_id, &[reference])
                .unwrap(),
            1
        );
    }
}

#[cfg(test)]
mod test_live_size_and_scope {
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use filefind_common::Database;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use indicatif::ProgressBar;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn move_uses_live_disk_size_when_file_grew_since_indexing() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let source = source_dir.join("growing.bin");
        let live_bytes = vec![b'a'; 64];
        fs::write(&source, &live_bytes).unwrap();

        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "LIVE-SIZE".into(),
                temp.path().to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let stale_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "growing.bin".into(),
            full_path: source.to_string_lossy().into_owned(),
            is_directory: false,
            size: 5,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&stale_entry).unwrap();

        let abort_flag = AtomicBool::new(false);
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };
        let progress_bar = ProgressBar::hidden();
        progress_bar.set_length(64);
        let destination = dest_dir.join("growing.bin");

        let result = move_indexed_file(
            &stale_entry,
            &source,
            &destination,
            "growing.bin",
            &progress_bar,
            &context,
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(progress_bar.position(), 64);
        assert_eq!(fs::read(&destination).unwrap(), live_bytes);
    }

    #[test]
    fn cross_device_copy_and_rollback_verify_against_live_disk_size() {
        let temp = TempDir::new().unwrap();
        let source_dir = temp.path().join("source");
        let dest_dir = temp.path().join("dest");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let source = source_dir.join("growing_copy.bin");
        let live_bytes = vec![b'z'; 96];
        fs::write(&source, &live_bytes).unwrap();

        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "COPY-LIVE".into(),
                temp.path().to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let stale_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "growing_copy.bin".into(),
            full_path: source.to_string_lossy().into_owned(),
            is_directory: false,
            size: 8,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&stale_entry).unwrap();

        let abort_flag = AtomicBool::new(false);
        let default_scope = IndexScope::default();
        let context = MoveContext {
            destination: &dest_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &default_scope,
        };
        let progress_bar = ProgressBar::hidden();
        progress_bar.set_length(96);
        let destination = dest_dir.join("growing_copy.bin");

        // Exercise verified copy path directly (simulating a cross-device move).
        let moved_size = move_indexed_file_with(
            &stale_entry,
            &source,
            &destination,
            "growing_copy.bin",
            &progress_bar,
            &context,
            move_by_verified_copy,
        )
        .expect("cross-device copy should verify against live 96-byte size, not stale 8-byte size");
        assert_eq!(moved_size, 96);
        assert_eq!(progress_bar.position(), 96);
        assert!(!source.exists());
        assert_eq!(fs::read(&destination).unwrap(), live_bytes);

        // Now simulate a failed reconciliation rollback via verified copy on another grown file.
        let unindexed_source = source_dir.join("unindexed_growth.bin");
        fs::write(&unindexed_source, &live_bytes).unwrap();
        let unindexed_entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "unindexed_growth.bin".into(),
            full_path: unindexed_source.to_string_lossy().into_owned(),
            is_directory: false,
            size: 8,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        let rollback_dest = dest_dir.join("unindexed_growth.bin");
        let rollback_bar = ProgressBar::hidden();
        rollback_bar.set_length(96);

        let rollback_result = move_indexed_file_with(
            &unindexed_entry,
            &unindexed_source,
            &rollback_dest,
            "unindexed_growth.bin",
            &rollback_bar,
            &context,
            move_by_verified_copy,
        );
        assert!(rollback_result.is_err(), "missing DB row should trigger rollback");
        assert_eq!(fs::read(&unindexed_source).unwrap(), live_bytes);
        assert!(!rollback_dest.exists());
        assert_eq!(rollback_bar.position(), 0);
    }

    /// Create an indexed file entry for `path` under `volume_id`.
    fn make_indexed_entry(volume_id: i64, path: &Path, size: u64) -> FileEntry {
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            full_path: path.to_string_lossy().into_owned(),
            is_directory: false,
            size,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }
    }

    #[test]
    fn move_out_of_scope_removes_source_from_index() {
        let temp = TempDir::new().unwrap();
        let indexed_root = temp.path().join("indexed");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&indexed_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let source_outside = indexed_root.join("export.txt");
        let source_identical = indexed_root.join("dup.txt");
        let dest_identical = outside_dir.join("dup.txt");
        fs::write(&source_outside, "export").unwrap();
        fs::write(&source_identical, "same").unwrap();
        fs::write(&dest_identical, "same").unwrap();

        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "SCOPE-TEST".into(),
                indexed_root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let entry_outside = make_indexed_entry(volume_id, &source_outside, 6);
        let entry_identical = make_indexed_entry(volume_id, &source_identical, 4);
        database.insert_file(&entry_outside).unwrap();
        database.insert_file(&entry_identical).unwrap();

        let scope = IndexScope::new(
            vec![indexed_root.to_string_lossy().into_owned()],
            Vec::new(),
            Vec::new(),
        );
        let abort_flag = AtomicBool::new(false);

        let outside_context = MoveContext {
            destination: &outside_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &scope,
        };
        let dest_outside = outside_dir.join("export.txt");
        move_indexed_file(
            &entry_outside,
            &source_outside,
            &dest_outside,
            "export.txt",
            &ProgressBar::hidden(),
            &outside_context,
        )
        .unwrap();
        assert!(!source_outside.exists());
        assert_eq!(fs::read_to_string(&dest_outside).unwrap(), "export");
        assert!(database.get_file_by_path(&entry_outside.full_path).unwrap().is_none());
        assert!(
            database
                .get_file_by_path(&dest_outside.to_string_lossy())
                .unwrap()
                .is_none()
        );

        // Force deduplication against an identical file outside configured roots deletes source without indexing destination.
        let force_outside_context = MoveContext {
            destination: &outside_dir,
            force_overwrite: true,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &scope,
        };
        move_indexed_file(
            &entry_identical,
            &source_identical,
            &dest_identical,
            "dup.txt",
            &ProgressBar::hidden(),
            &force_outside_context,
        )
        .unwrap();
        assert!(!source_identical.exists());
        assert_eq!(fs::read_to_string(&dest_identical).unwrap(), "same");
        assert!(database.get_file_by_path(&entry_identical.full_path).unwrap().is_none());
        assert!(
            database
                .get_file_by_path(&dest_identical.to_string_lossy())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn move_into_excluded_dir_removes_source_from_index() {
        let temp = TempDir::new().unwrap();
        let indexed_root = temp.path().join("indexed");
        let excluded_dir = indexed_root.join("ignored");
        fs::create_dir_all(&excluded_dir).unwrap();

        let source_excluded = indexed_root.join("skip.txt");
        fs::write(&source_excluded, "skip").unwrap();

        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "EXCL-TEST".into(),
                indexed_root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let entry_excluded = make_indexed_entry(volume_id, &source_excluded, 4);
        database.insert_file(&entry_excluded).unwrap();

        let scope = IndexScope::new(
            vec![indexed_root.to_string_lossy().into_owned()],
            vec!["ignored".to_string()],
            Vec::new(),
        );
        let abort_flag = AtomicBool::new(false);
        let excluded_context = MoveContext {
            destination: &excluded_dir,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &scope,
        };
        let dest_excluded = excluded_dir.join("skip.txt");
        move_indexed_file(
            &entry_excluded,
            &source_excluded,
            &dest_excluded,
            "skip.txt",
            &ProgressBar::hidden(),
            &excluded_context,
        )
        .unwrap();
        assert!(!source_excluded.exists());
        assert_eq!(fs::read_to_string(&dest_excluded).unwrap(), "skip");
        assert!(database.get_file_by_path(&entry_excluded.full_path).unwrap().is_none());
        assert!(
            database
                .get_file_by_path(&dest_excluded.to_string_lossy())
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod test_mover_mutation_gaps {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn move_candidate_path_style_live_size_and_destination_guards_work() {
        let dir = TempDir::new().unwrap();
        let real_file = dir.path().join("mapped.bin");
        fs::write(&real_file, b"hello world").unwrap();
        let entry = FileEntry::new(
            1,
            "mapped.bin".to_string(),
            r"\\server\share\mapped.bin".to_string(),
            false,
        );

        let mapped = MoveCandidate::from_mapped(entry.clone(), real_file.to_string_lossy().into_owned());
        assert_eq!(mapped.source_path, real_file);
        assert_eq!(candidate_live_size(&mapped), 11);

        let missing_mapped =
            MoveCandidate::from_mapped(entry, dir.path().join("nope.bin").to_string_lossy().into_owned());
        assert_eq!(missing_mapped.source_path, PathBuf::from(r"\\server\share\mapped.bin"));

        assert!(is_windows_style_path(r"\\server\share\a.txt"));
        assert!(is_windows_style_path(r"C:\folder\a.txt"));
        assert!(!is_windows_style_path("/unix/folder/a.txt"));

        assert!(reject_unexpected_destination(&real_file, false).is_err());
        assert!(reject_unexpected_destination(&real_file, true).is_ok());
        assert!(reject_unexpected_destination(&dir.path().join("absent.bin"), false).is_ok());

        let mut mappings = HashMap::new();
        mappings.insert(r"\\nas\media".to_string(), "M:".to_string());
        assert_eq!(
            resolve_stored_destination_key(Path::new("M:"), Some(&mappings)),
            r"\\nas\media"
        );
        assert_eq!(
            resolve_stored_destination_key(Path::new(r"M:\"), Some(&mappings)),
            r"\\nas\media"
        );
        assert_eq!(
            resolve_stored_destination_key(Path::new(r"M:\clip.mp4"), Some(&mappings)),
            r"\\nas\media\clip.mp4"
        );
    }
}

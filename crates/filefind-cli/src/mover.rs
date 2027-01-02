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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use cli_tools_common::{
    file_reference, format_size, paths_refer_to_same_entry, print_error, print_green, print_yellow,
};
use cli_tools_db::locks::{ActiveLockStore, LockRefusal, lock_or_skip};
use filefind_common::database::Database;
use filefind_common::types::FileEntry;
use filefind_common::{IndexScope, extract_drive_letter};

mod planning;
mod rollback;
mod transfer;

use planning::{
    SkipReason, SkippedFile, candidate_live_size, check_disk_space, cross_device_candidate_size, filter_candidates,
    resolve_destination,
};
use rollback::{restore_destination_backup, rollback_unreconciled_move, stage_destination_backup};
use transfer::{MoveError, move_single_file};
#[cfg(test)]
use transfer::{is_cross_device_error, move_by_verified_copy};

/// Size of the buffer used for chunked file copying (256 KB).
const COPY_BUFFER_SIZE: usize = 256 * 1024;

/// Printed on the first Ctrl+C.
const ABORT_MESSAGE: &str = "Stopping the current copy, its source file stays... (press Ctrl+C again to force quit)";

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
    /// Entry of the file that is on disk at the destination, when the index spells its path differently from `key`.
    replaced: Option<FileEntry>,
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
/// Ctrl+C stops the current copy at its next chunk, which keeps the source and leaves no partial file.
/// Updates the database after each successful move.
/// A missing destination directory is created once the user has confirmed the move.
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

    if destination.exists() && !destination.is_dir() {
        bail!(
            "Destination path exists but is not a directory: {}",
            destination.display()
        );
    }

    let requested_destination = destination;
    let destination = resolve_destination(requested_destination)?;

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
    let leaves_index = !resolve_destination_target(&destination, database, Some(path_mappings), index_scope)?.in_scope;
    print_move_plan(
        filter_result.files_to_move.len(),
        &destination,
        total_size,
        filter_result.already_at_destination,
        &filter_result.skipped_files,
        force_overwrite,
        leaves_index,
    );

    if !prompt_confirmation()? {
        println!("{}", "Move cancelled.".yellow());
        return Ok(());
    }

    if !requested_destination.exists() {
        fs::create_dir_all(requested_destination).with_context(|| {
            format!(
                "Failed to create destination directory: {}",
                requested_destination.display()
            )
        })?;
        println!("Created destination directory: {}", requested_destination.display());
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
        eprintln!("\n{}", ABORT_MESSAGE.yellow().bold());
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

/// Print the move plan before executing.
fn print_move_plan(
    file_count: usize,
    destination: &Path,
    total_size: u64,
    already_at_destination: u64,
    skipped_files: &[SkippedFile],
    force_overwrite: bool,
    leaves_index: bool,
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

    if leaves_index {
        println!(
            "{}",
            "The destination is not indexed, so the moved files leave the index".yellow()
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

        let lock_paths = [source_path.to_path_buf(), dest_path.clone()];
        let _lock_guard = match lock_or_skip(context.lock_store, &lock_paths, "move") {
            Ok(guard) => guard,
            Err(refusal) => {
                if let LockRefusal::Held(holder) = refusal {
                    summary.skipped_files.push(SkippedFile {
                        path: candidate.display_path.clone(),
                        reason: SkipReason::LockedByOtherTool(holder.tool),
                    });
                } else {
                    summary.failed += 1;
                    progress_bar.suspend(|| refusal.print_skipped("file", &candidate.display_path));
                }
                progress_bar.inc(candidate_size);
                continue;
            }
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
        // The destination file stays as it is, so its entry keeps its own spelling.
        let (key, name) = target
            .replaced
            .as_ref()
            .map_or((target.key.as_str(), file_name), |entry| {
                (entry.full_path.as_str(), entry.name.as_str())
            });
        database.reconcile_identical_file(&file.full_path, key, name)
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
///
/// A destination on no indexed volume is out of scope, since the index has no volume to store it under.
fn resolve_destination_target(
    destination: &Path,
    database: &Database,
    path_mappings: Option<&HashMap<String, String>>,
    index_scope: &IndexScope,
) -> Result<DestinationTarget> {
    let key = database.stored_destination_spelling(&resolve_stored_destination_key(destination, path_mappings))?;
    let in_scope = database
        .get_volume_for_path(&key)?
        .is_some_and(|volume| index_scope.is_included(&key, Some(&volume.mount_point)));
    Ok(DestinationTarget {
        key,
        in_scope,
        replaced: None,
    })
}

/// Return the entry of the existing file at `destination` when the index stores it in another spelling than `key`.
fn differently_spelled_entry(
    destination: &Path,
    key: &str,
    source_key: &str,
    database: &Database,
) -> Result<Option<FileEntry>> {
    let entry = database.get_file_by_path_ignoring_case(key)?;
    Ok(entry.filter(|entry| {
        entry.full_path != key
            && entry.full_path != source_key
            && !entry.is_directory
            && paths_refer_to_same_entry(&destination.with_file_name(&entry.name), destination)
    }))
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
    if let Some(replaced) = &target.replaced {
        return database.reconcile_moved_file_over(
            &file.full_path,
            &target.key,
            file_name,
            &replaced.full_path,
            reference,
        );
    }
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

/// Refuse to replace a directory, and to move a symbolic link onto the file it points to.
fn reject_unsafe_replacement(
    source: &Path,
    source_meta: &fs::Metadata,
    destination: &Path,
    destination_meta: &fs::Metadata,
) -> Result<(), MoveError> {
    if destination_meta.file_type().is_dir() {
        return Err(MoveError::Failed(anyhow::anyhow!(
            "Refusing to overwrite directory at destination: {}",
            destination.display()
        )));
    }
    if source_meta.file_type().is_symlink()
        && !destination_meta.file_type().is_symlink()
        && cli_tools_common::paths_refer_to_same_file(source, destination)
    {
        return Err(MoveError::Failed(anyhow::anyhow!(
            "Refusing to move symlink {} onto its own target {}",
            source.display(),
            destination.display()
        )));
    }
    Ok(())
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
    let mut target = resolve_destination_target(
        destination,
        context.database,
        context.path_mappings,
        context.index_scope,
    )
    .map_err(MoveError::Failed)?;

    if let Some(ref existing_dest_meta) = dest_meta {
        target.replaced = differently_spelled_entry(destination, &target.key, &file.full_path, context.database)
            .map_err(MoveError::Failed)?;
        reject_unsafe_replacement(source, &source_meta, destination, existing_dest_meta)?;

        // Only deduplicate two independent regular files so a symlink pointing to the source is never left dangling.
        if context.force_overwrite
            && source_meta.file_type().is_file()
            && existing_dest_meta.file_type().is_file()
            && !paths_refer_to_same_entry(source, destination)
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
    use cli_tools_db::locks::AcquireOutcome;
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    use super::*;
    use crate::test_utils::make_file;
    use filefind_common::types::{IndexedVolume, VolumeType};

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
    fn copy_that_is_aborted_between_chunks_keeps_the_source_and_no_partial_file() {
        let tree = TempDir::new().unwrap();
        let destination_directory = tree.path().join("destination");
        fs::create_dir(&destination_directory).unwrap();
        let source = tree.path().join("source.bin");
        let size = 64 * 1024 * 1024;
        File::create(&source).unwrap().set_len(size).unwrap();
        let abort_flag = AtomicBool::new(false);
        let progress_bar = ProgressBar::hidden();

        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                let start = Instant::now();
                while progress_bar.position() == 0 && start.elapsed() < Duration::from_secs(10) {
                    std::hint::spin_loop();
                }
                abort_flag.store(true, Ordering::SeqCst);
            });
            move_by_verified_copy(
                &source,
                &destination_directory.join("copy.bin"),
                size,
                &progress_bar,
                &abort_flag,
            )
        });

        assert!(matches!(result, Err(MoveError::Aborted)), "{result:?}");
        assert!(progress_bar.position() > 0 && progress_bar.position() < size);
        assert_eq!(fs::metadata(&source).unwrap().len(), size);
        assert_eq!(fs::read_dir(&destination_directory).unwrap().count(), 0);
        assert!(ABORT_MESSAGE.contains("Stopping the current copy"), "{ABORT_MESSAGE}");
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

    use super::planning::filter_files;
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
    fn move_candidate_live_size_and_destination_guards_work() {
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

#[cfg(test)]
#[cfg(windows)]
mod test_mapped_share_spelling {
    use cli_tools_common::PathChange;
    use cli_tools_common::test_support::TempTree;
    use filefind_common::IndexUpdater;
    use filefind_common::types::{IndexedVolume, VolumeType};

    use super::*;

    /// Share as the daemon stored it, which the configured mapping spells in lowercase.
    const STORED_SHARE: &str = r"\\NAS\Share";

    /// A temporary tree that stands for the mapped drive, with an index that stores it below the share.
    struct MappedShare {
        /// Files on the "mapped drive".
        tree: TempTree,
        /// Index database file.
        database_path: PathBuf,
        /// Index with the volume of the share.
        database: Database,
        /// Id of the volume.
        volume_id: i64,
        /// Mapping of the lowercase share to the drive that holds the tree.
        mappings: HashMap<String, String>,
    }

    impl MappedShare {
        fn new() -> Self {
            let tree = TempTree::new();
            let database_path = tree.path().join("filefind.redb");
            let database = Database::open(&database_path).unwrap();
            let volume_id = database
                .upsert_volume(&IndexedVolume::new(
                    "NAS".into(),
                    STORED_SHARE.into(),
                    VolumeType::Network,
                ))
                .unwrap();
            let drive = tree.path().to_string_lossy().chars().take(1).collect();
            Self {
                mappings: HashMap::from([(STORED_SHARE.to_lowercase(), drive)]),
                tree,
                database_path,
                database,
                volume_id,
            }
        }

        /// Path of `relative` as the index stores it below the share.
        fn stored(&self, relative: &str) -> String {
            let local = self.tree.path().join(relative);
            let below_drive = local.to_string_lossy().chars().skip(2).collect::<String>();
            format!("{STORED_SHARE}{below_drive}")
        }

        /// Write the file `relative` and index it below the share.
        fn add_file(&self, relative: &str, contents: &str) -> FileEntry {
            let path = self.tree.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let entry = FileEntry::new(self.volume_id, name, self.stored(relative), false);
            self.database.insert_file(&entry).unwrap();
            entry
        }

        /// Move `entry` from `source` into `directory` and return whether that succeeded.
        fn move_into(&self, entry: &FileEntry, source: &str, directory: &str, force: bool) -> bool {
            let destination = self.tree.path().join(directory);
            let candidate = MoveCandidate {
                entry: entry.clone(),
                source_path: self.tree.path().join(source),
                display_path: source.to_string(),
            };
            let abort_flag = AtomicBool::new(false);
            let context = MoveContext {
                destination: &destination,
                force_overwrite: force,
                database: &self.database,
                abort_flag: &abort_flag,
                lock_store: None,
                path_mappings: Some(&self.mappings),
                index_scope: &IndexScope::default(),
            };
            execute_candidate_moves(&[&candidate], 0, 0, Vec::new(), &context).moved == 1
        }

        fn indexed_paths(&self) -> Vec<String> {
            let mut paths: Vec<String> = self
                .database
                .get_all_files()
                .unwrap()
                .into_iter()
                .map(|entry| entry.full_path)
                .collect();
            paths.sort();
            paths
        }
    }

    #[test]
    fn moved_file_takes_the_spelling_of_the_rows_around_it() {
        let share = MappedShare::new();
        share.add_file(r"Dest\other.mkv", "other");
        let entry = share.add_file(r"src\movie.mkv", "movie");

        assert!(share.move_into(&entry, r"src\movie.mkv", "dest", false));

        assert_eq!(
            share.indexed_paths(),
            [share.stored(r"Dest\movie.mkv"), share.stored(r"Dest\other.mkv")]
        );
    }

    #[test]
    fn share_without_rows_takes_the_spelling_of_its_volume() {
        let share = MappedShare::new();
        fs::create_dir(share.tree.path().join("dest")).unwrap();
        let entry = share.add_file(r"src\movie.mkv", "movie");
        share.database.delete_file_by_path(&entry.full_path).unwrap();
        let local_volume = IndexedVolume::new("LOCAL".into(), r"Q:\src".into(), VolumeType::Local);
        let volume_id = share.database.upsert_volume(&local_volume).unwrap();
        let entry = FileEntry::new(volume_id, "movie.mkv".into(), r"Q:\src\movie.mkv".into(), false);
        share.database.insert_file(&entry).unwrap();

        assert!(share.move_into(&entry, r"src\movie.mkv", "dest", false));

        assert_eq!(share.indexed_paths(), [share.stored(r"dest\movie.mkv")]);
    }

    #[test]
    fn forced_move_leaves_one_row_for_a_differently_spelled_destination() {
        for (contents, kept_name) in [("new", "movie.mkv"), ("old", "Movie.mkv")] {
            let share = MappedShare::new();
            share.add_file(r"dest\Movie.mkv", "old");
            let entry = share.add_file(r"src\movie.mkv", contents);

            assert!(share.move_into(&entry, r"src\movie.mkv", "dest", true));

            // An identical file is not moved, so the destination keeps its file and its name.
            assert_eq!(share.indexed_paths(), [share.stored(&format!(r"dest\{kept_name}"))]);
            let moved = share.tree.path().join(r"dest\movie.mkv");
            assert_eq!(fs::read_to_string(moved).unwrap(), contents);
            assert!(!share.tree.path().join(r"src\movie.mkv").exists());
        }
    }

    #[test]
    fn later_rename_of_the_directory_takes_the_moved_row_along() {
        let share = MappedShare::new();
        share.add_file(r"dest\other.mkv", "other");
        let entry = share.add_file(r"src\movie.mkv", "movie");
        assert!(share.move_into(&entry, r"src\movie.mkv", "dest", false));

        let updater = IndexUpdater::open_at(&share.database_path, IndexScope::default()).unwrap();
        let change = PathChange::moved_directory(share.stored("dest"), share.stored("renamed"));
        let report = updater.apply(&[change]);

        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(
            share.indexed_paths(),
            [share.stored(r"renamed\movie.mkv"), share.stored(r"renamed\other.mkv")]
        );
    }
}

#[cfg(test)]
mod test_unindexed_destination {
    use std::cell::Cell;

    use cli_tools_common::test_support::TempTree;
    use filefind_common::types::{IndexedVolume, VolumeType};

    use super::*;

    #[test]
    fn files_move_once_and_leave_the_index() {
        let tree = TempTree::new();
        let indexed = tree.path().join("indexed");
        let outside = tree.path().join("outside");
        fs::create_dir(&indexed).unwrap();
        fs::create_dir(&outside).unwrap();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "INDEXED".into(),
                indexed.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let abort_flag = AtomicBool::new(false);
        let transfers = Cell::new(0);
        // No configured paths, so the scope itself includes every path.
        let context = MoveContext {
            destination: &outside,
            force_overwrite: false,
            database: &database,
            abort_flag: &abort_flag,
            lock_store: None,
            path_mappings: None,
            index_scope: &IndexScope::default(),
        };

        for name in ["one.txt", "two.txt"] {
            let source = indexed.join(name);
            fs::write(&source, name).unwrap();
            let entry = FileEntry::new(volume_id, name.into(), source.to_string_lossy().into_owned(), false);
            database.insert_file(&entry).unwrap();
            let destination = outside.join(name);

            let moved = move_indexed_file_with(
                &entry,
                &source,
                &destination,
                name,
                &ProgressBar::hidden(),
                &context,
                |from, to, size, progress_bar, abort_flag| {
                    transfers.set(transfers.get() + 1);
                    move_single_file(from, to, size, progress_bar, abort_flag)
                },
            );

            assert!(matches!(moved, Ok(7)), "{moved:?}");
            assert!(!source.exists());
            assert_eq!(fs::read_to_string(&destination).unwrap(), name);
        }

        assert_eq!(transfers.get(), 2);
        assert_eq!(database.get_all_files().unwrap(), Vec::new());
    }
}

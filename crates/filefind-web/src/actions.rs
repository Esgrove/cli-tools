//! File system actions invoked from the web UI (reveal, trash, and move).
//!
//! Every action validates that target paths belong to the indexed dataset before touching the filesystem,
//! coordinates destructive operations with `cli-tools-db`'s cross-tool [`ActiveLockStore`],
//! and reconciles successful mutations back into the filefind index.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use cli_tools_common::{
    MoveResult, OverwritePolicy, PathChange, TargetReservations, has_name_windows_trims, move_to_trash,
    paths_refer_to_same_entry, safe_move_file, with_verbatim_prefix,
};
use cli_tools_db::locks::{ActiveLockStore, FileLockGuard, LockRefusal, lock_or_skip};
use filefind_common::normalize_drive_root;
use serde::Serialize;

use crate::source::ReconcileOutcome;
use crate::state::AppState;

/// Per-path outcome returned by batch file actions (`trash` or `move`).
#[derive(Debug, Clone, Serialize)]
pub struct FileActionItemResult {
    /// Original indexed path that was acted upon.
    pub source_path: String,
    /// Destination path when moved, or `None` for trash operations.
    pub destination_path: Option<String>,
    /// Whether this path succeeded on disk.
    pub ok: bool,
    /// Diagnostic message on failure or skip.
    pub message: Option<String>,
}

/// Summary response returned by `POST /api/files/trash` and `POST /api/files/move`.
#[derive(Debug, Clone, Serialize)]
pub struct FileActionReport {
    /// Count of paths that succeeded.
    pub succeeded: usize,
    /// Count of paths that failed or were skipped.
    pub failed: usize,
    /// Synchronization status of the index after applying completed filesystem changes.
    pub index_status: IndexSyncStatus,
    /// Per-path results in request order.
    pub results: Vec<FileActionItemResult>,
    /// Index reconciliation warnings, if any.
    pub warnings: Vec<String>,
}

/// Index synchronization status after a batch of filesystem mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexSyncStatus {
    /// Database and live index reflect every completed filesystem change.
    UpToDate,
    /// Filesystem mutations succeeded and changes were queued, but live daemon refresh is pending.
    Pending,
    /// Filesystem mutations succeeded, but persisting or applying index updates failed.
    Failed,
}

/// Reveal an indexed file or directory in the operating system's native file manager.
///
/// # Errors
/// Returns an error if the path is not indexed, does not exist on disk, or spawning the file manager fails.
pub fn reveal_indexed_path(state: &AppState, raw_path: &str) -> Result<()> {
    reveal_indexed_path_with(state, raw_path, spawn_file_manager_reveal)
}

/// Reveal an indexed file or directory using a caller-supplied reveal adapter.
///
/// # Errors
/// Returns an error if the path is empty, not indexed, does not exist on disk, or the reveal adapter fails.
pub fn reveal_indexed_path_with<F>(state: &AppState, raw_path: &str, reveal_fn: F) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    if raw_path.is_empty() {
        bail!("Path cannot be empty");
    }
    if !state.source.contains_path(raw_path)? {
        bail!("Refusing to reveal path that is not present in the filefind index");
    }

    let path = Path::new(raw_path);
    let on_disk = disk_path(path);
    if !on_disk.exists() {
        bail!("Path does not exist on disk: {raw_path}");
    }
    if on_disk != path {
        bail!("The file manager cannot show a name that ends in a space or a dot: {raw_path}");
    }

    reveal_fn(path)
}

/// Move one or more indexed files to the operating system trash and reconcile the index.
///
/// # Errors
/// Returns an error if the request is empty, locking cannot be initialized, or index lookup fails
/// before any filesystem mutation occurs.
pub fn trash_indexed_paths(state: &AppState, paths: &[String]) -> Result<FileActionReport> {
    trash_indexed_paths_with(state, paths, |path| {
        if path_is_verbatim(path) {
            bail!("The trash cannot take a name that ends in a space or a dot");
        }
        Ok(move_to_trash(path)?)
    })
}

/// Move one or more indexed files using a caller-supplied trash adapter and reconcile the index.
///
/// Preserves and reconciles earlier successes when later items in the batch encounter errors.
/// The adapter gets the path to open on disk,
/// which on Windows is the `\\?\` form of an indexed path with a name that ends in a space or a dot.
///
/// # Errors
/// Returns an error if the request is empty, locking cannot be initialized,
/// or index verification fails before any path is mutated.
pub fn trash_indexed_paths_with<F>(state: &AppState, paths: &[String], trash_fn: F) -> Result<FileActionReport>
where
    F: FnMut(&Path) -> Result<()>,
{
    trash_with_store(state, paths, trash_fn, open_lock_store)
}

/// Move one or more indexed files into `destination_dir` using `safe_move_file` and reconcile the index.
///
/// Preserves and reconciles earlier successes when later items in the batch encounter errors.
/// When several sources have the same name, the first one is moved and the others fail,
/// so `overwrite` only replaces files that are not part of the batch.
/// A source that is already in the destination keeps its name ahead of every other source.
///
/// # Errors
/// Returns an error if no paths are supplied, the destination directory is invalid, locking fails,
/// or index verification fails before any path is mutated.
pub fn move_indexed_paths(
    state: &AppState,
    paths: &[String],
    destination_dir: &str,
    overwrite: bool,
) -> Result<FileActionReport> {
    move_with_store(state, paths, destination_dir, overwrite, open_lock_store)
}

/// Implement [`trash_indexed_paths_with`] with the lock store that `open_store` returns.
fn trash_with_store(
    state: &AppState,
    paths: &[String],
    mut trash_fn: impl FnMut(&Path) -> Result<()>,
    open_store: impl FnOnce() -> Result<Option<ActiveLockStore>>,
) -> Result<FileActionReport> {
    if paths.is_empty() {
        bail!("No paths supplied for trash action");
    }

    let lock_store = open_store()?;
    let mut results = Vec::with_capacity(paths.len());
    let mut changes = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut first_lookup_error: Option<anyhow::Error> = None;

    for raw_path in paths {
        if raw_path.is_empty() {
            failed += 1;
            results.push(failed_item(raw_path.clone(), "Empty path"));
            continue;
        }

        match state.source.contains_path(raw_path) {
            Ok(true) => {}
            Ok(false) => {
                failed += 1;
                results.push(failed_item(raw_path.clone(), "Path is not in the filefind index"));
                continue;
            }
            Err(error) => {
                failed += 1;
                results.push(failed_item(
                    raw_path.clone(),
                    format!("Failed to verify path in index: {error}"),
                ));
                if first_lookup_error.is_none() {
                    first_lookup_error = Some(error);
                }
                continue;
            }
        }

        let path_buf = PathBuf::from(raw_path);
        let on_disk = disk_path(&path_buf);
        let is_directory = on_disk.is_dir();
        let directory = is_directory.then_some(path_buf.as_path());
        let lock_paths = std::slice::from_ref(&path_buf);
        let _guard = match acquire_lock_guard(lock_store.as_ref(), lock_paths, directory, "trash") {
            Ok(guard) => guard,
            Err(message) => {
                failed += 1;
                results.push(failed_item(raw_path.clone(), message));
                continue;
            }
        };

        match trash_fn(&on_disk) {
            Ok(()) => {
                succeeded += 1;
                changes.push(PathChange::Removed {
                    path: path_buf,
                    is_directory,
                });
                results.push(FileActionItemResult {
                    source_path: raw_path.clone(),
                    destination_path: None,
                    ok: true,
                    message: None,
                });
            }
            Err(error) => {
                failed += 1;
                results.push(failed_item(
                    raw_path.clone(),
                    format!("Failed to move to trash: {error}"),
                ));
            }
        }
    }

    if succeeded == 0
        && changes.is_empty()
        && let Some(lookup_error) = first_lookup_error
    {
        return Err(lookup_error);
    }

    let (index_status, warnings) = reconcile_completed_changes(state, &changes);
    Ok(FileActionReport {
        succeeded,
        failed,
        index_status,
        results,
        warnings,
    })
}

/// Implement [`move_indexed_paths`] with the lock store that `open_store` returns.
fn move_with_store(
    state: &AppState,
    paths: &[String],
    destination_dir: &str,
    overwrite: bool,
    open_store: impl FnOnce() -> Result<Option<ActiveLockStore>>,
) -> Result<FileActionReport> {
    if paths.is_empty() {
        bail!("No paths supplied for move action");
    }

    if destination_dir.is_empty() {
        bail!("Destination directory cannot be empty");
    }
    // A bare drive such as "D:" names the current directory of that drive, so it is read as the drive root.
    let destination_root = normalize_drive_root(Path::new(destination_dir));
    let destination_root = destination_root.as_path();
    if !destination_root.is_absolute() {
        bail!("Destination directory must be an absolute path: {destination_dir}");
    }
    if !disk_path(destination_root).is_dir() {
        bail!("Destination directory does not exist or is not a directory: {destination_dir}");
    }

    let policy = if overwrite {
        OverwritePolicy::Overwrite
    } else {
        OverwritePolicy::Skip
    };
    let lock_store = open_store()?;
    let mut reservations = reserve_sources_in_place(paths, destination_root);
    let mut results = Vec::with_capacity(paths.len());
    let mut changes = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut first_lookup_error: Option<anyhow::Error> = None;

    for raw_path in paths {
        let outcome = match move_single_indexed_path(
            state,
            raw_path,
            destination_root,
            policy,
            lock_store.as_ref(),
            &mut reservations,
            &mut changes,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                let message = format!("Failed to verify path in index: {error}");
                if first_lookup_error.is_none() {
                    first_lookup_error = Some(error);
                }
                FileActionItemResult {
                    source_path: raw_path.clone(),
                    destination_path: None,
                    ok: false,
                    message: Some(message),
                }
            }
        };
        if outcome.ok {
            succeeded += 1;
        } else {
            failed += 1;
        }
        results.push(outcome);
    }

    if succeeded == 0
        && changes.is_empty()
        && let Some(lookup_error) = first_lookup_error
    {
        return Err(lookup_error);
    }

    let (index_status, warnings) = reconcile_completed_changes(state, &changes);
    Ok(FileActionReport {
        succeeded,
        failed,
        index_status,
        results,
        warnings,
    })
}

/// Build a failed [`FileActionItemResult`] with no destination path.
fn failed_item(source_path: String, message: impl Into<String>) -> FileActionItemResult {
    FileActionItemResult {
        source_path,
        destination_path: None,
        ok: false,
        message: Some(message.into()),
    }
}

/// Apply completed filesystem changes to the selected index and map the result into status and warnings.
fn reconcile_completed_changes(state: &AppState, changes: &[PathChange]) -> (IndexSyncStatus, Vec<String>) {
    match state.source.reconcile_path_changes(changes) {
        ReconcileOutcome::UpToDate => (IndexSyncStatus::UpToDate, Vec::new()),
        ReconcileOutcome::Pending(message) => (IndexSyncStatus::Pending, vec![message]),
        ReconcileOutcome::Failed(message) => (IndexSyncStatus::Failed, vec![message]),
    }
}

/// Reserve the targets of the sources that are already in `destination_root`.
fn reserve_sources_in_place(paths: &[String], destination_root: &Path) -> TargetReservations {
    let mut reservations = TargetReservations::new();
    for source in paths.iter().map(Path::new) {
        if let Some(file_name) = source.file_name() {
            let target = destination_root.join(file_name);
            if is_in_place(source, &target) {
                reservations.reserve(&target);
            }
        }
    }
    reservations
}

/// Whether a source is already the directory entry at its target.
fn is_in_place(source: &Path, target: &Path) -> bool {
    paths_refer_to_same_entry(&disk_path(source), &disk_path(target))
}

/// Move one validated indexed path into `destination_root` and record any [`PathChange`].
fn move_single_indexed_path(
    state: &AppState,
    raw_path: &str,
    destination_root: &Path,
    policy: OverwritePolicy,
    lock_store: Option<&ActiveLockStore>,
    reservations: &mut TargetReservations,
    changes: &mut Vec<PathChange>,
) -> Result<FileActionItemResult> {
    if raw_path.is_empty() {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Empty path".to_string()),
        });
    }

    if !state.source.contains_path(raw_path)? {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Path is not in the filefind index".to_string()),
        });
    }

    let source_path = PathBuf::from(raw_path);
    let source_on_disk = disk_path(&source_path);
    let is_directory = source_on_disk.is_dir();
    let Some(file_name) = source_path.file_name() else {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Path has no file name".to_string()),
        });
    };
    let target_path = destination_root.join(file_name);
    if !is_in_place(&source_path, &target_path) && !reservations.reserve(&target_path) {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: false,
            message: Some("Another source of this move has the same name".to_string()),
        });
    }
    let lock_paths = [source_path.clone(), target_path.clone()];
    let directory = is_directory.then_some(source_path.as_path());
    let _guard = match acquire_lock_guard(lock_store, &lock_paths, directory, "move") {
        Ok(guard) => guard,
        Err(message) => {
            return Ok(FileActionItemResult {
                source_path: raw_path.to_string(),
                destination_path: Some(target_path.to_string_lossy().into_owned()),
                ok: false,
                message: Some(message),
            });
        }
    };

    let item = match safe_move_file(&source_on_disk, &disk_path(&target_path), policy, None) {
        Ok(MoveResult::Renamed | MoveResult::CopiedAndRemoved) => {
            let dest_str = target_path.to_string_lossy().into_owned();
            changes.push(PathChange::Moved {
                from: source_path,
                to: target_path,
                is_directory,
            });
            FileActionItemResult {
                source_path: raw_path.to_string(),
                destination_path: Some(dest_str),
                ok: true,
                message: None,
            }
        }
        Ok(MoveResult::Unchanged) => FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: true,
            message: Some("Source and destination are the same file".to_string()),
        },
        Ok(MoveResult::SkippedExisting) => FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: false,
            message: Some("Destination file already exists".to_string()),
        },
        Err(error) => FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: false,
            message: Some(format!("Failed to move file: {error}")),
        },
    };
    Ok(item)
}

/// Open the shared `cli-tools.redb` active lock store when enabled, failing closed on errors or active legacy workers.
fn open_lock_store() -> Result<Option<ActiveLockStore>> {
    ActiveLockStore::open_default_optional("filefind-web")
}

/// Acquire a cross-tool lock guard on `paths` when the lock store is available.
///
/// For an action on a whole `directory`, a file below it that another tool holds refuses the lock as well.
fn acquire_lock_guard(
    store: Option<&ActiveLockStore>,
    paths: &[PathBuf],
    directory: Option<&Path>,
    operation: &str,
) -> std::result::Result<Option<FileLockGuard>, String> {
    let locked = lock_or_skip(store, paths, operation).and_then(|guard| {
        let (Some(store), Some(directory)) = (store, directory) else {
            return Ok(guard);
        };
        match store.find_lock_below(directory) {
            Ok(None) => Ok(guard),
            Ok(Some(holder)) => Err(LockRefusal::Held(Box::new(holder))),
            Err(error) => Err(LockRefusal::Failed(error)),
        }
    });
    locked.map_err(|refusal| match refusal {
        LockRefusal::Held(holder) => format!(
            "Locked by {} ({}) with PID {}",
            holder.tool, holder.operation, holder.pid
        ),
        LockRefusal::Failed(error) => format!("Failed to acquire file lock: {error}"),
    })
}

/// Launch the OS file manager highlighting `path` without inheriting stdio.
fn spawn_file_manager_reveal(path: &Path) -> Result<()> {
    cli_tools_common::reveal_path(path)
        .with_context(|| format!("Failed to reveal {} in the file manager", path.display()))
}

/// The path to open on disk for an indexed path.
///
/// Windows trims trailing spaces and dots from every name of a path it opens,
/// so an indexed path with such a name would reach a sibling without them.
/// That path is opened in its `\\?\` form, which Windows takes as spelled.
/// Every other path, and every path on other platforms, is opened as it is.
fn disk_path(indexed: &Path) -> PathBuf {
    if cfg!(windows) && has_name_windows_trims(indexed) {
        with_verbatim_prefix(indexed)
    } else {
        indexed.to_path_buf()
    }
}

/// Whether `path` is in the Windows `\\?\` form, which only [`disk_path`] produces from an indexed path.
fn path_is_verbatim(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim())
}

#[cfg(test)]
mod test_batch_action_counts {
    use std::sync::{Arc, RwLock};

    use filefind_common::memory_index::MemoryIndex;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};

    use super::*;
    use crate::source::{InProcessSource, WebDataSource};

    fn state_with_indexed_paths(paths: &[PathBuf]) -> AppState {
        let mut index = MemoryIndex::new();
        index.upsert_volume(IndexedVolume {
            id: Some(1),
            serial_number: "TEST".to_string(),
            label: Some("Test".to_string()),
            mount_point: "/".to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });
        for (idx, path) in paths.iter().enumerate() {
            let full_path = path.to_string_lossy().into_owned();
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            index.upsert_file(&FileEntry {
                id: Some(i64::try_from(idx + 1).unwrap()),
                volume_id: 1,
                parent_id: None,
                name,
                full_path,
                is_directory: false,
                size: 16,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            });
        }
        let shared = Arc::new(RwLock::new(index));
        let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
            shared, None, None,
        )));
        AppState::new(source, true, 100, &[])
    }

    #[test]
    fn trash_batch_accumulates_exact_success_and_failure_counts() {
        let directory = tempfile::tempdir().unwrap();
        let file_one = directory.path().join("one.txt");
        let file_two = directory.path().join("two.txt");
        let failing_file = directory.path().join("fail.txt");
        let failing_two = directory.path().join("fail_two.txt");
        std::fs::write(&file_one, "one").unwrap();
        std::fs::write(&file_two, "two").unwrap();
        std::fs::write(&failing_file, "fail").unwrap();
        std::fs::write(&failing_two, "fail2").unwrap();

        let state = state_with_indexed_paths(&[
            file_one.clone(),
            file_two.clone(),
            failing_file.clone(),
            failing_two.clone(),
        ]);

        let report = trash_indexed_paths_with(
            &state,
            &[
                String::new(),
                "   ".to_string(),
                directory.path().join("unindexed.txt").to_string_lossy().into_owned(),
                file_one.to_string_lossy().into_owned(),
                file_two.to_string_lossy().into_owned(),
                failing_file.to_string_lossy().into_owned(),
                failing_two.to_string_lossy().into_owned(),
            ],
            |path| {
                if path == failing_file || path == failing_two {
                    anyhow::bail!("simulated trash error");
                }
                std::fs::remove_file(path)?;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(report.succeeded, 2);
        assert_eq!(report.failed, 5);
        assert_eq!(report.results.len(), 7);
        assert_eq!(report.results.iter().filter(|item| item.ok).count(), 2);
        assert_eq!(report.results.iter().filter(|item| !item.ok).count(), 5);
    }

    #[test]
    fn move_batch_accumulates_exact_success_and_failure_counts() {
        let directory = tempfile::tempdir().unwrap();
        let source_dir = directory.path().join("src");
        let dest_dir = directory.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();
        let file_one = source_dir.join("alpha.txt");
        let file_two = source_dir.join("beta.txt");
        std::fs::write(&file_one, "alpha").unwrap();
        std::fs::write(&file_two, "beta").unwrap();

        let state = state_with_indexed_paths(&[file_one.clone(), file_two.clone()]);
        let report = move_indexed_paths(
            &state,
            &[
                file_one.to_string_lossy().into_owned(),
                file_two.to_string_lossy().into_owned(),
                source_dir.join("not_indexed.txt").to_string_lossy().into_owned(),
            ],
            &dest_dir.to_string_lossy(),
            false,
        )
        .unwrap();

        assert_eq!(report.succeeded, 2);
        assert_eq!(report.failed, 1);
        assert!(dest_dir.join("alpha.txt").is_file());
        assert!(dest_dir.join("beta.txt").is_file());
    }
}

#[cfg(test)]
mod test_exact_path_preservation {
    use std::sync::{Arc, RwLock};

    use filefind_common::memory_index::MemoryIndex;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};

    use super::*;
    use crate::source::{InProcessSource, WebDataSource};

    fn state_with_indexed_paths(paths: &[PathBuf]) -> AppState {
        let mut index = MemoryIndex::new();
        index.upsert_volume(IndexedVolume {
            id: Some(1),
            serial_number: "TEST".to_string(),
            label: Some("Test".to_string()),
            mount_point: "/".to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        });
        for (idx, path) in paths.iter().enumerate() {
            let full_path = path.to_string_lossy().into_owned();
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            index.upsert_file(&FileEntry {
                id: Some(i64::try_from(idx + 1).unwrap()),
                volume_id: 1,
                parent_id: None,
                name,
                full_path,
                is_directory: false,
                size: 16,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            });
        }
        let shared = Arc::new(RwLock::new(index));
        let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
            shared, None, None,
        )));
        AppState::new(source, true, 100, &[])
    }

    #[test]
    fn trash_targets_exact_trailing_space_sibling() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("report");
        let spaced = directory.path().join("report ");
        let state = state_with_indexed_paths(&[plain, spaced.clone()]);

        let mut trashed = Vec::new();
        let spaced_str = spaced.to_string_lossy().into_owned();
        let report = trash_indexed_paths_with(&state, std::slice::from_ref(&spaced_str), |path| {
            trashed.push(path.to_path_buf());
            Ok(())
        })
        .unwrap();

        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(trashed, vec![with_verbatim_prefix(&spaced)]);
        assert_eq!(report.results[0].source_path, spaced_str);
    }

    #[test]
    fn move_requires_an_absolute_destination() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.txt");
        std::fs::write(&file, "report").unwrap();
        let state = state_with_indexed_paths(std::slice::from_ref(&file));
        let paths = [file.to_string_lossy().into_owned()];

        for destination in ["relative/destination", ".", "..", "destination"] {
            let error = move_indexed_paths(&state, &paths, destination, false).unwrap_err();
            assert!(error.to_string().contains("absolute path"), "{destination}: {error}");
        }
        assert!(file.is_file());
    }

    #[cfg(windows)]
    #[test]
    fn move_reads_a_bare_drive_as_the_drive_root_and_refuses_a_rooted_path_without_a_drive() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.txt");
        std::fs::write(&file, "report").unwrap();
        let state = state_with_indexed_paths(std::slice::from_ref(&file));
        let unindexed = [directory.path().join("unindexed.txt").to_string_lossy().into_owned()];
        let system_drive = std::env::var("SystemDrive").unwrap();

        let report = move_indexed_paths(&state, &unindexed, &system_drive, false).unwrap();
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(
            report.results[0].message.as_deref(),
            Some("Path is not in the filefind index")
        );

        for destination in [r"\Windows", "/Windows", "C:Windows"] {
            let error =
                move_indexed_paths(&state, &[file.to_string_lossy().into_owned()], destination, false).unwrap_err();
            assert!(error.to_string().contains("absolute path"), "{destination}: {error}");
        }
        assert!(file.is_file());
    }

    /// The `\\?\` form of an absolute path, which Windows opens without trimming trailing spaces and dots.
    #[cfg(windows)]
    fn exact(path: &Path) -> PathBuf {
        PathBuf::from(format!(r"\\?\{}", path.display()))
    }

    #[cfg(windows)]
    #[test]
    fn trash_removes_the_trailing_space_or_dot_entry_and_keeps_its_sibling() {
        for suffix in [" ", ".", ". ."] {
            let directory = tempfile::tempdir().unwrap();
            let plain = directory.path().join("report");
            let exotic = directory.path().join(format!("report{suffix}"));
            std::fs::write(&plain, "plain").unwrap();
            std::fs::write(exact(&exotic), "exotic").unwrap();
            let state = state_with_indexed_paths(&[plain.clone(), exotic.clone()]);
            let exotic_str = exotic.to_string_lossy().into_owned();

            let report = trash_indexed_paths_with(&state, std::slice::from_ref(&exotic_str), |path| {
                std::fs::remove_file(path)?;
                Ok(())
            })
            .unwrap();

            assert_eq!(report.succeeded, 1, "{suffix:?}: {:?}", report.results);
            assert_eq!(report.results[0].source_path, exotic_str);
            assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain", "{suffix:?}");
            assert!(std::fs::symlink_metadata(exact(&exotic)).is_err(), "{suffix:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn trash_of_a_missing_trailing_space_entry_does_not_touch_its_sibling() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("report");
        let spaced = directory.path().join("report ");
        std::fs::write(&plain, "plain").unwrap();
        let state = state_with_indexed_paths(&[plain.clone(), spaced.clone()]);

        let report = trash_indexed_paths_with(&state, &[spaced.to_string_lossy().into_owned()], |path| {
            std::fs::remove_file(path)?;
            Ok(())
        })
        .unwrap();

        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain");
    }

    #[cfg(windows)]
    #[test]
    fn move_preserves_a_trailing_space_in_the_source_name() {
        let directory = tempfile::tempdir().unwrap();
        let source_dir = directory.path().join("src");
        let destination = directory.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let plain = source_dir.join("report");
        let spaced = source_dir.join("report ");
        std::fs::write(&plain, "plain").unwrap();
        std::fs::write(exact(&spaced), "spaced").unwrap();
        let state = state_with_indexed_paths(&[plain.clone(), spaced.clone()]);
        let spaced_str = spaced.to_string_lossy().into_owned();

        let report = move_indexed_paths(
            &state,
            std::slice::from_ref(&spaced_str),
            &destination.to_string_lossy(),
            false,
        )
        .unwrap();

        assert_eq!(report.succeeded, 1, "{:?}", report.results);
        assert_eq!(report.results[0].source_path, spaced_str);
        assert_eq!(
            report.results[0].destination_path.as_deref(),
            Some(destination.join("report ").to_string_lossy().as_ref())
        );
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain");
        assert!(std::fs::symlink_metadata(exact(&spaced)).is_err());
        assert_eq!(
            std::fs::read_to_string(exact(&destination.join("report "))).unwrap(),
            "spaced"
        );
        assert!(!destination.join("report").exists());
    }

    #[cfg(windows)]
    #[test]
    fn move_of_a_missing_trailing_space_entry_does_not_touch_its_sibling() {
        let directory = tempfile::tempdir().unwrap();
        let source_dir = directory.path().join("src");
        let destination = directory.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        let plain = source_dir.join("report");
        let spaced = source_dir.join("report ");
        std::fs::write(&plain, "plain").unwrap();
        let state = state_with_indexed_paths(&[plain.clone(), spaced.clone()]);

        let report = move_indexed_paths(
            &state,
            &[spaced.to_string_lossy().into_owned()],
            &destination.to_string_lossy(),
            false,
        )
        .unwrap();

        assert_eq!(report.succeeded, 0, "{:?}", report.results);
        assert_eq!(report.failed, 1);
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain");
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn reveal_of_a_trailing_space_entry_never_shows_its_sibling() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("report");
        let spaced = directory.path().join("report ");
        std::fs::write(&plain, "plain").unwrap();
        let state = state_with_indexed_paths(&[plain, spaced.clone()]);
        let spaced_str = spaced.to_string_lossy().into_owned();

        let mut revealed = None;
        let missing = reveal_indexed_path_with(&state, &spaced_str, |path| {
            revealed = Some(path.to_path_buf());
            Ok(())
        });
        assert!(missing.is_err());
        assert_eq!(revealed, None);

        std::fs::write(exact(&spaced), "spaced").unwrap();
        let unsupported = reveal_indexed_path_with(&state, &spaced_str, |path| {
            revealed = Some(path.to_path_buf());
            Ok(())
        })
        .unwrap_err();
        assert!(unsupported.to_string().contains("space or a dot"), "{unsupported}");
        assert_eq!(revealed, None);
    }

    #[cfg(unix)]
    #[test]
    fn move_preserves_trailing_space_in_source_and_destination() {
        let directory = tempfile::tempdir().unwrap();
        let source_dir = directory.path().join("src");
        let plain_dst = directory.path().join("dst");
        let spaced_dst = directory.path().join("dst ");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&plain_dst).unwrap();
        std::fs::create_dir_all(&spaced_dst).unwrap();

        let plain = source_dir.join("report");
        let spaced = source_dir.join("report ");
        std::fs::write(&plain, "plain").unwrap();
        std::fs::write(&spaced, "spaced").unwrap();

        let state = state_with_indexed_paths(&[plain.clone(), spaced.clone()]);
        let spaced_str = spaced.to_string_lossy().into_owned();
        let spaced_dst_str = spaced_dst.to_string_lossy().into_owned();
        let report = move_indexed_paths(&state, std::slice::from_ref(&spaced_str), &spaced_dst_str, false).unwrap();

        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.results[0].source_path, spaced_str);
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "plain");
        assert!(!spaced.exists());
        assert_eq!(std::fs::read_to_string(spaced_dst.join("report ")).unwrap(), "spaced");
        assert!(!plain_dst.join("report").exists());
        assert!(!plain_dst.join("report ").exists());
    }

    #[cfg(unix)]
    #[test]
    fn reveal_targets_exact_trailing_space_sibling_and_rejects_empty_path() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("report");
        let spaced = directory.path().join("report ");
        std::fs::write(&plain, "plain").unwrap();
        std::fs::write(&spaced, "spaced").unwrap();

        let state = state_with_indexed_paths(&[plain, spaced.clone()]);
        let spaced_str = spaced.to_string_lossy().into_owned();
        let mut revealed = None;
        reveal_indexed_path_with(&state, &spaced_str, |path| {
            revealed = Some(path.to_path_buf());
            Ok(())
        })
        .unwrap();

        assert_eq!(revealed, Some(spaced));
        assert!(reveal_indexed_path_with(&state, "", |_| Ok(())).is_err());
        assert!(move_indexed_paths(&state, std::slice::from_ref(&spaced_str), "", false).is_err());
    }
}

#[cfg(test)]
mod test_move_name_collisions {
    use std::sync::{Arc, RwLock};

    use cli_tools_common::test_support::TempTree;
    use filefind_common::memory_index::MemoryIndex;
    use filefind_common::types::FileEntry;

    use super::*;
    use crate::source::{InProcessSource, WebDataSource};

    /// Build a tree with the given files and an application state that has each of them indexed.
    fn tree_with_indexed_files(files: &[(&str, &str)]) -> (TempTree, AppState) {
        let tree = TempTree::new();
        tree.dir("dest");
        let mut index = MemoryIndex::new();
        for (position, (relative, content)) in files.iter().enumerate() {
            tree.file_with(relative, content);
            let path = tree.join(relative);
            index.upsert_file(&FileEntry {
                id: Some(i64::try_from(position + 1).unwrap()),
                volume_id: 1,
                parent_id: None,
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                full_path: path.to_string_lossy().into_owned(),
                is_directory: false,
                size: content.len() as u64,
                created_time: None,
                modified_time: None,
                mft_reference: None,
            });
        }
        let source = InProcessSource::from_memory_index(Arc::new(RwLock::new(index)), None, None);
        let state = AppState::new(Arc::new(WebDataSource::InProcess(source)), true, 100, &[]);
        (tree, state)
    }

    fn overwrite_move(tree: &TempTree, state: &AppState, sources: &[&str]) -> FileActionReport {
        let paths: Vec<String> = sources
            .iter()
            .map(|relative| tree.join(relative).to_string_lossy().into_owned())
            .collect();
        move_indexed_paths(state, &paths, &tree.join("dest").to_string_lossy(), true).unwrap()
    }

    fn assert_second_collides(report: &FileActionReport) {
        assert_eq!((report.succeeded, report.failed), (1, 1), "{:?}", report.results);
        assert!(report.results[0].ok);
        assert!(!report.results[1].ok);
        let message = report.results[1].message.as_deref().unwrap();
        assert!(message.contains("same name"), "{message}");
    }

    #[test]
    fn second_source_with_the_same_name_stays_in_place() {
        let (tree, state) = tree_with_indexed_files(&[("a/notes.txt", "first"), ("b/notes.txt", "second")]);

        let report = overwrite_move(&tree, &state, &["a/notes.txt", "b/notes.txt"]);

        assert_second_collides(&report);
        assert_eq!(tree.read("dest/notes.txt"), "first");
        assert_eq!(tree.read("b/notes.txt"), "second");
        assert!(!tree.join("a/notes.txt").exists());
    }

    #[test]
    fn names_that_differ_in_letter_case_collide() {
        let (tree, state) = tree_with_indexed_files(&[("a/Notes.txt", "first"), ("b/notes.txt", "second")]);

        let report = overwrite_move(&tree, &state, &["a/Notes.txt", "b/notes.txt"]);

        assert_second_collides(&report);
        assert_eq!(tree.read("dest/Notes.txt"), "first");
        assert_eq!(tree.read("b/notes.txt"), "second");
    }

    #[test]
    fn source_already_in_the_destination_is_not_replaced() {
        let (tree, state) = tree_with_indexed_files(&[("dest/notes.txt", "kept"), ("b/notes.txt", "second")]);

        let report = overwrite_move(&tree, &state, &["dest/notes.txt", "b/notes.txt"]);

        assert_second_collides(&report);
        assert_eq!(tree.read("dest/notes.txt"), "kept");
        assert_eq!(tree.read("b/notes.txt"), "second");
    }

    #[test]
    fn source_already_in_the_destination_is_not_replaced_by_an_earlier_source() {
        let (tree, state) = tree_with_indexed_files(&[("b/notes.txt", "second"), ("dest/notes.txt", "kept")]);

        let report = overwrite_move(&tree, &state, &["b/notes.txt", "dest/notes.txt"]);

        assert_eq!((report.succeeded, report.failed), (1, 1), "{:?}", report.results);
        assert!(!report.results[0].ok);
        assert!(report.results[1].ok);
        assert_eq!(tree.read("dest/notes.txt"), "kept");
        assert_eq!(tree.read("b/notes.txt"), "second");
    }

    #[test]
    fn single_source_still_replaces_an_existing_destination_file() {
        let (tree, state) = tree_with_indexed_files(&[("a/notes.txt", "new")]);
        tree.file_with("dest/notes.txt", "old");

        let report = overwrite_move(&tree, &state, &["a/notes.txt"]);

        assert_eq!((report.succeeded, report.failed), (1, 0), "{:?}", report.results);
        assert_eq!(tree.read("dest/notes.txt"), "new");
        assert!(!tree.join("a/notes.txt").exists());
    }
}

#[cfg(test)]
mod test_locks_inside_directories {
    use std::sync::{Arc, RwLock};

    use cli_tools_db::locks::AcquireOutcome;
    use filefind_common::memory_index::MemoryIndex;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use tempfile::TempDir;

    use super::*;
    use crate::source::{InProcessSource, WebDataSource};

    /// An indexed directory with one file that another tool may hold.
    struct LockedDirectory {
        /// Parent of the directory, the lock database, and the destination of moves.
        temp: TempDir,
        /// The indexed directory.
        directory: PathBuf,
        /// State whose index holds the directory.
        state: AppState,
    }

    impl LockedDirectory {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let directory = temp.path().join("dir");
            std::fs::create_dir(&directory).unwrap();
            std::fs::create_dir(temp.path().join("destination")).unwrap();
            std::fs::write(directory.join("file.mkv"), "video").unwrap();
            let mut index = MemoryIndex::new();
            let mut volume = IndexedVolume::new("TEST".into(), "/".into(), VolumeType::Local);
            volume.id = Some(1);
            index.upsert_volume(volume);
            index.upsert_file(&FileEntry::new(
                1,
                "dir".into(),
                directory.to_string_lossy().into_owned(),
                true,
            ));
            let source = InProcessSource::from_memory_index(Arc::new(RwLock::new(index)), None, None);
            let state = AppState::new(Arc::new(WebDataSource::InProcess(source)), true, 100, &[]);
            Self { temp, directory, state }
        }

        fn store(&self, tool: &str) -> ActiveLockStore {
            ActiveLockStore::open_at(self.temp.path().join("cli-tools.redb"), tool).unwrap()
        }

        fn paths(&self) -> Vec<String> {
            vec![self.directory.to_string_lossy().into_owned()]
        }

        fn trash(&self) -> FileActionReport {
            trash_with_store(
                &self.state,
                &self.paths(),
                |path| Ok(std::fs::remove_dir_all(path)?),
                || Ok(Some(self.store("filefind-web"))),
            )
            .unwrap()
        }

        fn move_to_destination(&self) -> FileActionReport {
            let destination = self.temp.path().join("destination");
            move_with_store(
                &self.state,
                &self.paths(),
                &destination.to_string_lossy(),
                false,
                || Ok(Some(self.store("filefind-web"))),
            )
            .unwrap()
        }
    }

    #[test]
    fn a_held_file_inside_a_directory_refuses_its_trash_and_its_move() {
        let fixture = LockedDirectory::new();
        let holder = fixture.store("vconvert");
        let file = fixture.directory.join("file.mkv");
        let outcome = holder.try_acquire(std::slice::from_ref(&file), "convert").unwrap();
        assert!(matches!(outcome, AcquireOutcome::Acquired(_)));

        for report in [fixture.trash(), fixture.move_to_destination()] {
            assert_eq!((report.succeeded, report.failed), (0, 1));
            let message = report.results[0].message.as_deref().unwrap();
            assert!(message.contains("vconvert (convert)"), "{message}");
            assert!(file.is_file());
        }

        drop(outcome);
        assert_eq!(fixture.move_to_destination().succeeded, 1);
        assert!(!fixture.directory.exists());
    }

    #[test]
    fn a_directory_without_held_files_is_trashed() {
        let fixture = LockedDirectory::new();

        assert_eq!(fixture.trash().succeeded, 1);
        assert!(!fixture.directory.exists());
    }
}

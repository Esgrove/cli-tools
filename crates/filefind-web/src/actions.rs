//! File system actions invoked from the web UI (reveal, trash, and move).
//!
//! Every action validates that target paths belong to the indexed dataset before touching the filesystem,
//! coordinates destructive operations with `cli-tools-db`'s cross-tool [`ActiveLockStore`],
//! and reconciles successful mutations back into the filefind index.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use cli_tools_common::{MoveResult, OverwritePolicy, PathChange, safe_move_file};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore, FileLockGuard};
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
    if !path.exists() {
        bail!("Path does not exist on disk: {raw_path}");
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
        trash::delete(path).map_err(|error| anyhow::anyhow!("{error}"))
    })
}

/// Move one or more indexed files using a caller-supplied trash adapter and reconcile the index.
///
/// Preserves and reconciles earlier successes when later items in the batch encounter errors.
///
/// # Errors
/// Returns an error if the request is empty, locking cannot be initialized,
/// or index verification fails before any path is mutated.
pub fn trash_indexed_paths_with<F>(state: &AppState, paths: &[String], mut trash_fn: F) -> Result<FileActionReport>
where
    F: FnMut(&Path) -> Result<()>,
{
    if paths.is_empty() {
        bail!("No paths supplied for trash action");
    }

    let lock_store = open_lock_store()?;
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
        let is_directory = path_buf.is_dir();
        let _guard = match acquire_lock_guard(lock_store.as_ref(), std::slice::from_ref(&path_buf), "trash") {
            Ok(guard) => guard,
            Err(message) => {
                failed += 1;
                results.push(failed_item(raw_path.clone(), message));
                continue;
            }
        };

        match trash_fn(&path_buf) {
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

/// Move one or more indexed files into `destination_dir` using `safe_move_file` and reconcile the index.
///
/// Preserves and reconciles earlier successes when later items in the batch encounter errors.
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
    if paths.is_empty() {
        bail!("No paths supplied for move action");
    }

    if destination_dir.is_empty() {
        bail!("Destination directory cannot be empty");
    }
    let destination_root = Path::new(destination_dir);
    if !destination_root.is_dir() {
        bail!("Destination directory does not exist or is not a directory: {destination_dir}");
    }

    let policy = if overwrite {
        OverwritePolicy::Overwrite
    } else {
        OverwritePolicy::Skip
    };
    let lock_store = open_lock_store()?;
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

/// Move one validated indexed path into `destination_root` and record any [`PathChange`].
fn move_single_indexed_path(
    state: &AppState,
    raw_path: &str,
    destination_root: &Path,
    policy: OverwritePolicy,
    lock_store: Option<&ActiveLockStore>,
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
    let is_directory = source_path.is_dir();
    let Some(file_name) = source_path.file_name() else {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Path has no file name".to_string()),
        });
    };
    let target_path = destination_root.join(file_name);
    let lock_paths = [source_path.clone(), target_path.clone()];
    let _guard = match acquire_lock_guard(lock_store, &lock_paths, "move") {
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

    let item = match safe_move_file(&source_path, &target_path, policy, None) {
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

/// Acquire a cross-tool lock guard when the lock store is available.
fn acquire_lock_guard(
    store: Option<&ActiveLockStore>,
    paths: &[PathBuf],
    operation: &str,
) -> std::result::Result<Option<FileLockGuard>, String> {
    let Some(store) = store else {
        return Ok(None);
    };
    match store.try_acquire(paths, operation) {
        Ok(AcquireOutcome::Acquired(guard)) => Ok(Some(guard)),
        Ok(AcquireOutcome::AlreadyLocked(holder)) => Err(format!(
            "Locked by {} ({}) with PID {}",
            holder.tool, holder.operation, holder.pid
        )),
        Err(error) => Err(format!("Failed to acquire file lock: {error}")),
    }
}

/// Launch the OS file manager highlighting `path` without inheriting stdio.
#[cfg(target_os = "macos")]
fn spawn_file_manager_reveal(path: &Path) -> Result<()> {
    Command::new("open")
        .arg("-R")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to reveal {} in Finder", path.display()))?;
    Ok(())
}

/// Launch the OS file manager highlighting `path` without inheriting stdio.
#[cfg(target_os = "windows")]
fn spawn_file_manager_reveal(path: &Path) -> Result<()> {
    let argument = format!("/select,{}", path.display());
    Command::new("explorer")
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to reveal {} in Explorer", path.display()))?;
    Ok(())
}

/// Launch the OS file manager opening the parent directory of `path` without inheriting stdio.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn spawn_file_manager_reveal(path: &Path) -> Result<()> {
    let target = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to open {} in file manager", target.display()))?;
    Ok(())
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
        assert_eq!(trashed, vec![spaced]);
        assert_eq!(report.results[0].source_path, spaced_str);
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

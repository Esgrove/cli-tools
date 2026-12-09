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

use crate::state::AppState;

/// Per-path outcome returned by batch file actions (`trash` or `move`).
#[derive(Debug, Clone, Serialize)]
pub struct FileActionItemResult {
    /// Original indexed path that was acted upon.
    pub source_path: String,
    /// Destination path when moved, or `None` for trash operations.
    pub destination_path: Option<String>,
    /// Whether this path succeeded.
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
    /// Per-path results in request order.
    pub results: Vec<FileActionItemResult>,
    /// Index reconciliation warnings, if any.
    pub warnings: Vec<String>,
}

/// Reveal an indexed file or directory in the operating system's native file manager.
///
/// # Errors
/// Returns an error if the path is not indexed, does not exist on disk, or spawning the file manager fails.
pub fn reveal_indexed_path(state: &AppState, raw_path: &str) -> Result<()> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        bail!("Path cannot be empty");
    }
    if !state.source.contains_path(trimmed)? {
        bail!("Refusing to reveal path that is not present in the filefind index");
    }

    let path = Path::new(trimmed);
    if !path.exists() {
        bail!("Path does not exist on disk: {trimmed}");
    }

    spawn_file_manager_reveal(path)
}

/// Move one or more indexed files to the operating system trash and reconcile the index.
///
/// # Errors
/// Returns an error if the request is empty or index lookup fails.
pub fn trash_indexed_paths(state: &AppState, paths: &[String]) -> Result<FileActionReport> {
    if paths.is_empty() {
        bail!("No paths supplied for trash action");
    }

    let lock_store = open_lock_store_best_effort();
    let mut results = Vec::with_capacity(paths.len());
    let mut changes = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for raw_path in paths {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            failed += 1;
            results.push(FileActionItemResult {
                source_path: raw_path.clone(),
                destination_path: None,
                ok: false,
                message: Some("Empty path".to_string()),
            });
            continue;
        }

        if !state.source.contains_path(trimmed)? {
            failed += 1;
            results.push(FileActionItemResult {
                source_path: trimmed.to_string(),
                destination_path: None,
                ok: false,
                message: Some("Path is not in the filefind index".to_string()),
            });
            continue;
        }

        let path_buf = PathBuf::from(trimmed);
        let is_directory = path_buf.is_dir();
        let _guard = match acquire_lock_guard(lock_store.as_ref(), std::slice::from_ref(&path_buf), "trash") {
            Ok(guard) => guard,
            Err(message) => {
                failed += 1;
                results.push(FileActionItemResult {
                    source_path: trimmed.to_string(),
                    destination_path: None,
                    ok: false,
                    message: Some(message),
                });
                continue;
            }
        };

        match trash::delete(&path_buf) {
            Ok(()) => {
                succeeded += 1;
                changes.push(PathChange::Removed {
                    path: path_buf,
                    is_directory,
                });
                results.push(FileActionItemResult {
                    source_path: trimmed.to_string(),
                    destination_path: None,
                    ok: true,
                    message: None,
                });
            }
            Err(error) => {
                failed += 1;
                results.push(FileActionItemResult {
                    source_path: trimmed.to_string(),
                    destination_path: None,
                    ok: false,
                    message: Some(format!("Failed to move to trash: {error}")),
                });
            }
        }
    }

    let mut warnings = Vec::new();
    if !changes.is_empty()
        && let Err(error) = state.source.reconcile_path_changes(&changes)
    {
        warnings.push(format!("Index reconciliation warning: {error}"));
    }

    Ok(FileActionReport {
        succeeded,
        failed,
        results,
        warnings,
    })
}

/// Move one or more indexed files into `destination_dir` using `safe_move_file` and reconcile the index.
///
/// # Errors
/// Returns an error if no paths are supplied, the destination directory is invalid, or index lookup fails.
pub fn move_indexed_paths(
    state: &AppState,
    paths: &[String],
    destination_dir: &str,
    overwrite: bool,
) -> Result<FileActionReport> {
    if paths.is_empty() {
        bail!("No paths supplied for move action");
    }

    let destination_trimmed = destination_dir.trim();
    if destination_trimmed.is_empty() {
        bail!("Destination directory cannot be empty");
    }
    let destination_root = Path::new(destination_trimmed);
    if !destination_root.is_dir() {
        bail!("Destination directory does not exist or is not a directory: {destination_trimmed}");
    }

    let policy = if overwrite {
        OverwritePolicy::Overwrite
    } else {
        OverwritePolicy::Skip
    };
    let lock_store = open_lock_store_best_effort();
    let mut results = Vec::with_capacity(paths.len());
    let mut changes = Vec::new();
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for raw_path in paths {
        let outcome = move_single_indexed_path(
            state,
            raw_path,
            destination_root,
            policy,
            lock_store.as_ref(),
            &mut changes,
        )?;
        if outcome.ok {
            succeeded += 1;
        } else {
            failed += 1;
        }
        results.push(outcome);
    }

    let mut warnings = Vec::new();
    if !changes.is_empty()
        && let Err(error) = state.source.reconcile_path_changes(&changes)
    {
        warnings.push(format!("Index reconciliation warning: {error}"));
    }

    Ok(FileActionReport {
        succeeded,
        failed,
        results,
        warnings,
    })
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
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(FileActionItemResult {
            source_path: raw_path.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Empty path".to_string()),
        });
    }

    if !state.source.contains_path(trimmed)? {
        return Ok(FileActionItemResult {
            source_path: trimmed.to_string(),
            destination_path: None,
            ok: false,
            message: Some("Path is not in the filefind index".to_string()),
        });
    }

    let source_path = PathBuf::from(trimmed);
    let is_directory = source_path.is_dir();
    let Some(file_name) = source_path.file_name() else {
        return Ok(FileActionItemResult {
            source_path: trimmed.to_string(),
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
                source_path: trimmed.to_string(),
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
                source_path: trimmed.to_string(),
                destination_path: Some(dest_str),
                ok: true,
                message: None,
            }
        }
        Ok(MoveResult::Unchanged) => FileActionItemResult {
            source_path: trimmed.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: true,
            message: Some("Source and destination are the same file".to_string()),
        },
        Ok(MoveResult::SkippedExisting) => FileActionItemResult {
            source_path: trimmed.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: false,
            message: Some("Destination file already exists".to_string()),
        },
        Err(error) => FileActionItemResult {
            source_path: trimmed.to_string(),
            destination_path: Some(target_path.to_string_lossy().into_owned()),
            ok: false,
            message: Some(format!("Failed to move file: {error}")),
        },
    };
    Ok(item)
}

/// Open the shared `cli-tools.redb` active lock store, skipping under unit tests.
fn open_lock_store_best_effort() -> Option<ActiveLockStore> {
    if cfg!(test) {
        return None;
    }
    ActiveLockStore::open_default("filefind-web").ok()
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

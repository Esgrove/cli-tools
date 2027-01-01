//! Undoing a move whose index update failed, and the backup of a destination file that the move replaces.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use indicatif::ProgressBar;

use super::transfer::MoveError;

/// Temporary backup directory holding an overwritten destination until reconciliation succeeds.
pub(super) struct DestinationBackup {
    /// Sibling temporary directory keeping the backed-up destination isolated.
    pub(super) directory: tempfile::TempDir,
    /// Full path of the backed-up entry inside `directory`.
    pub(super) backup_path: PathBuf,
}

/// Stage an existing destination entry into a sibling temporary directory before overwriting it.
pub(super) fn stage_destination_backup(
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

/// Move a file back to `source` and restore any replaced destination backup when index reconciliation fails.
pub(super) fn rollback_unreconciled_move(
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

/// Restore a previously backed-up destination file if a replacement move fails.
pub(super) fn restore_destination_backup(backup: Option<DestinationBackup>, destination: &Path) -> Result<()> {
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

#[cfg(test)]
mod test_rollback {
    use tempfile::TempDir;

    use super::*;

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

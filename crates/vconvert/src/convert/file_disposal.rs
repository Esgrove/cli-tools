//! Removing replaced files for video convert.
//!
//! Deletes or trashes originals and subtitle sidecars once their output is in place,
//! and swaps a muxed output over its input using a hidden sibling backup directory when both share the same path.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_common::{OverwritePolicy, RegularFileIdentity, dispose_verified_regular_file_with};

use super::VideoConvert;
use crate::observer::DeleteMethod;
use crate::types::SubtitleFile;

/// Regular-file identities captured for one [`SubtitleFile`] before ffmpeg reads it.
///
/// A paired sidecar (`.idx` and `.sub`) is checked as a unit so neither file is deleted
/// if the other changed during muxing.
pub(super) struct CapturedSubtitleSidecar<'a> {
    /// Every on-disk file belonging to this sidecar and its pre-mux identity.
    files: Vec<(&'a Path, Option<RegularFileIdentity>)>,
}

impl VideoConvert<'_> {
    /// Delete a file, or move it to the trash unless permanent deletion is configured.
    pub(super) fn delete_file(&self, path: &Path) -> Result<()> {
        self.remove_path_with_method(path, path)?;
        self.observer.file_removed(path);
        Ok(())
    }

    /// Delete a file and report a failure to the observer instead of returning it.
    pub(super) fn delete_file_reporting_failure(&self, path: &Path) {
        if let Err(error) = self.delete_file(path) {
            self.observer.delete_failed(path, &error);
        }
    }

    /// Delete only the subtitle sidecars whose files still match the identities captured before ffmpeg ran.
    ///
    /// If any file in a paired sidecar (`.idx`/`.sub`) changed, the entire pair is left intact on disk.
    pub(super) fn delete_verified_subtitle_files(&self, sidecars: &[CapturedSubtitleSidecar<'_>]) {
        for sidecar in sidecars {
            let mut verified = Vec::with_capacity(sidecar.files.len());
            let mut changed_path: Option<&Path> = None;
            for &(path, expected) in &sidecar.files {
                match expected {
                    Some(expected_identity) if RegularFileIdentity::capture(path).ok() == Some(expected_identity) => {
                        verified.push((path, expected_identity));
                    }
                    _ => {
                        changed_path = Some(path);
                        break;
                    }
                }
            }

            if let Some(path) = changed_path {
                let error = anyhow::anyhow!(
                    "Refusing to delete subtitle sidecar that changed during muxing: {}",
                    path.display()
                );
                self.observer.delete_failed(path, &error);
                continue;
            }

            for (path, expected_identity) in verified {
                let dispose_result = dispose_verified_regular_file_with(path, expected_identity, |staged| {
                    self.remove_staged_file_io(staged, path)
                });
                match dispose_result {
                    Ok(()) => self.observer.file_removed(path),
                    Err(error) => {
                        let error = anyhow::Error::new(error);
                        self.observer.delete_failed(path, &error);
                    }
                }
            }
        }
    }

    /// Move a staged output into `final_output` while backing up `input` inside a hidden sibling directory.
    ///
    /// The backup keeps `input`'s original filename so moving it to Trash preserves the visible name.
    /// Emits `file_renamed(input, final_output)` so indexes refresh the entry's path and file reference
    /// without recording removal of the hidden backup path.
    pub(super) fn replace_input_with_output(
        &self,
        input: &Path,
        final_output: &Path,
        staged_output: &Path,
    ) -> Result<()> {
        let (backup_dir, backup) = reserve_hidden_backup(input)?;
        if let Err(error) = std::fs::rename(input, &backup) {
            let _ = std::fs::remove_dir(&backup_dir);
            return Err(error).context("Failed to move original file aside before replacement");
        }

        if let Err(error) = std::fs::rename(staged_output, final_output) {
            if let Err(restore_error) = std::fs::rename(&backup, input) {
                anyhow::bail!(
                    "Failed to move muxed subtitle output into place: {error}, failed to restore original file: {restore_error}"
                );
            }
            let _ = std::fs::remove_dir(&backup_dir);
            return Err(error).context("Failed to move muxed subtitle output into place");
        }

        self.observer.file_renamed(input, final_output);
        if let Err(error) = self.remove_path_with_method(&backup, input) {
            self.observer.delete_failed(&backup, &error);
        } else {
            let _ = std::fs::remove_dir(&backup_dir);
        }
        Ok(())
    }

    /// Replace an existing non-directory `target` with `source`, staging `target` aside until the rename succeeds.
    ///
    /// If installing `source` fails, `target` is restored without emitting removal or rename events.
    /// Once `source` is installed, the staged backup is deleted or trashed.
    /// On successful disposal `file_removed(target)` is emitted before `file_renamed(source, target)`.
    /// If disposal fails, the backup is preserved, `delete_failed` is reported, and `file_renamed` is still emitted.
    pub(super) fn rename_over_existing_target(&self, source: &Path, target: &Path) -> Result<()> {
        self.rename_over_existing_target_with(source, target, |backup, display_path| {
            self.remove_path_with_method(backup, display_path)
        })
    }

    /// Testable implementation of [`Self::rename_over_existing_target`] accepting a custom disposal callback.
    pub(super) fn rename_over_existing_target_with(
        &self,
        source: &Path,
        target: &Path,
        dispose: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        std::fs::symlink_metadata(source)
            .with_context(|| format!("Failed to inspect source file {}", source.display()))?;
        if std::fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_dir()) {
            anyhow::bail!("Refusing to replace existing directory: {}", target.display());
        }

        let (backup_dir, backup) = reserve_hidden_backup(target)?;
        if let Err(error) = std::fs::rename(target, &backup) {
            let _ = std::fs::remove_dir(&backup_dir);
            return Err(error).context("Failed to move existing output aside before replacement");
        }

        if let Err(error) = cli_tools_common::safe_rename(source, target, OverwritePolicy::Error) {
            if std::fs::symlink_metadata(target).is_ok() {
                anyhow::bail!(
                    "Failed to rename {} to {}: {error}. Could not restore existing output because another entry appeared; original output is preserved at {}",
                    source.display(),
                    target.display(),
                    backup.display()
                );
            }
            if let Err(restore_error) = std::fs::rename(&backup, target) {
                anyhow::bail!(
                    "Failed to rename {} to {}: {error}. Failed to restore existing output: {restore_error}; original output is preserved at {}",
                    source.display(),
                    target.display(),
                    backup.display()
                );
            }
            let _ = std::fs::remove_dir(&backup_dir);
            return Err(error.into());
        }

        match dispose(&backup, target) {
            Ok(()) => {
                let _ = std::fs::remove_dir(&backup_dir);
                self.observer.file_removed(target);
            }
            Err(error) => {
                self.observer.delete_failed(&backup, &error);
            }
        }
        self.observer.file_renamed(source, target);
        Ok(())
    }

    /// Remove `actual_path` using permanent deletion or trash, reporting `display_path` to the observer.
    fn remove_path_with_method(&self, actual_path: &Path, display_path: &Path) -> Result<()> {
        // Use direct delete if configured or if on a Windows network drive (trash doesn't work there)
        if self.options.delete || cli_tools_common::is_network_path(actual_path) {
            self.observer.deleting(display_path, DeleteMethod::Delete);
            std::fs::remove_file(actual_path).context("Failed to delete original file")?;
        } else {
            self.observer.deleting(display_path, DeleteMethod::Trash);
            if cfg!(test) {
                std::fs::remove_file(actual_path).context("Failed to move original file to trash")?;
            } else {
                cli_tools_common::move_to_trash(actual_path).context("Failed to move original file to trash")?;
            }
        }
        Ok(())
    }

    /// Remove a staged regular file using the caller's delete or trash policy, returning an `io::Result`.
    fn remove_staged_file_io(&self, staged_path: &Path, display_path: &Path) -> std::io::Result<()> {
        if self.options.delete || cli_tools_common::is_network_path(display_path) {
            self.observer.deleting(display_path, DeleteMethod::Delete);
            std::fs::remove_file(staged_path)
        } else {
            self.observer.deleting(display_path, DeleteMethod::Trash);
            if cfg!(test) {
                std::fs::remove_file(staged_path)
            } else {
                cli_tools_common::move_to_trash(staged_path)
            }
        }
    }
}

/// Capture the pre-mux regular-file identities of every file in `subtitle_files`.
pub(super) fn capture_subtitle_identities(subtitle_files: &[SubtitleFile]) -> Vec<CapturedSubtitleSidecar<'_>> {
    subtitle_files
        .iter()
        .map(|subtitle_file| CapturedSubtitleSidecar {
            files: subtitle_file
                .paths_to_delete()
                .into_iter()
                .map(|path| (path, RegularFileIdentity::capture(path).ok()))
                .collect(),
        })
        .collect()
}

/// Reserve a hidden temporary directory beside `input` and a backup path inside it that keeps `input`'s filename.
///
/// Putting the original filename inside a hidden directory ensures concurrent scans skip it
/// and moving the backup to Trash preserves the user-visible filename.
fn reserve_hidden_backup(input: &Path) -> Result<(PathBuf, PathBuf)> {
    let parent = input
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = input.file_name().context("Input path has no file name for backup")?;
    let backup_dir = tempfile::Builder::new()
        .prefix(".vconvert-backup-")
        .tempdir_in(parent)
        .context("Failed to reserve hidden backup directory")?
        .keep();
    let backup_path = backup_dir.join(file_name);
    Ok((backup_dir, backup_path))
}

#[cfg(test)]
mod test_removal_events {
    use std::sync::Mutex;

    use super::*;
    use crate::observer::ConvertObserver;
    use crate::options::ConvertOptions;

    /// Observer that records removed files.
    #[derive(Default)]
    struct RemovalRecorder {
        removed: Mutex<Vec<PathBuf>>,
    }

    impl ConvertObserver for RemovalRecorder {
        fn file_removed(&self, path: &Path) {
            self.removed.lock().unwrap().push(path.to_path_buf());
        }
    }

    fn deleting_converter(recorder: &RemovalRecorder) -> VideoConvert<'_> {
        VideoConvert::new(
            ConvertOptions {
                delete: true,
                ..ConvertOptions::default()
            },
            recorder,
        )
    }

    #[test]
    fn deleted_files_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("original.avi");
        std::fs::write(&path, b"video").unwrap();
        let recorder = RemovalRecorder::default();

        deleting_converter(&recorder).delete_file(&path).unwrap();

        assert!(!path.exists());
        assert_eq!(*recorder.removed.lock().unwrap(), vec![path]);
    }

    #[test]
    fn failed_deletions_are_not_reported() {
        let directory = tempfile::tempdir().unwrap();
        let recorder = RemovalRecorder::default();

        deleting_converter(&recorder).delete_file_reporting_failure(&directory.path().join("missing.avi"));

        assert_eq!(*recorder.removed.lock().unwrap(), Vec::<PathBuf>::new());
    }
}

#[cfg(test)]
mod test_in_place_replacement {
    use std::sync::Mutex;

    use super::*;
    use crate::observer::ConvertObserver;
    use crate::options::ConvertOptions;

    #[derive(Default)]
    struct ReplacementRecorder {
        renamed: Mutex<Vec<(PathBuf, PathBuf)>>,
        removed: Mutex<Vec<PathBuf>>,
        delete_failed: Mutex<Vec<PathBuf>>,
    }

    impl ConvertObserver for ReplacementRecorder {
        fn file_renamed(&self, from: &Path, to: &Path) {
            self.renamed
                .lock()
                .unwrap()
                .push((from.to_path_buf(), to.to_path_buf()));
        }

        fn file_removed(&self, path: &Path) {
            self.removed.lock().unwrap().push(path.to_path_buf());
        }

        fn delete_failed(&self, path: &Path, _error: &anyhow::Error) {
            self.delete_failed.lock().unwrap().push(path.to_path_buf());
        }
    }

    #[test]
    fn in_place_replacement_emits_move_and_does_not_report_backup_removal() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("Movie.x265.mkv");
        let staged = directory.path().join(".vconvert-staged.mkv");
        std::fs::write(&input, b"original").unwrap();
        std::fs::write(&staged, b"muxed").unwrap();
        let recorder = ReplacementRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                delete: true,
                ..ConvertOptions::default()
            },
            &recorder,
        );

        converter.replace_input_with_output(&input, &input, &staged).unwrap();

        assert_eq!(std::fs::read(&input).unwrap(), b"muxed");
        assert_eq!(*recorder.renamed.lock().unwrap(), vec![(input.clone(), input)]);
        assert_eq!(*recorder.removed.lock().unwrap(), Vec::<PathBuf>::new());
        let entries: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["Movie.x265.mkv"]);
    }

    #[test]
    fn verified_subtitle_disposal_reports_removal_only_for_unchanged_sidecars_and_keeps_edited_pairs() {
        let directory = tempfile::tempdir().unwrap();
        let unchanged_srt = directory.path().join("Film.Finnish.srt");
        let edited_srt = directory.path().join("Film.English.srt");
        let idx = directory.path().join("Film.Swedish.idx");
        let sub = directory.path().join("Film.Swedish.sub");
        std::fs::write(&unchanged_srt, b"unchanged").unwrap();
        std::fs::write(&edited_srt, b"before").unwrap();
        std::fs::write(&idx, b"idx").unwrap();
        std::fs::write(&sub, b"sub-before").unwrap();

        let sidecars = vec![
            SubtitleFile {
                path: unchanged_srt.clone(),
                extension: "srt".to_string(),
                paired_sub_path: None,
            },
            SubtitleFile {
                path: edited_srt.clone(),
                extension: "srt".to_string(),
                paired_sub_path: None,
            },
            SubtitleFile {
                path: idx.clone(),
                extension: "idx".to_string(),
                paired_sub_path: Some(sub.clone()),
            },
        ];
        let captured = capture_subtitle_identities(&sidecars);

        // Simulate atomic edits to edited_srt and the paired .sub while ffmpeg was running.
        let srt_tmp = directory.path().join("Film.English.srt.tmp");
        std::fs::write(&srt_tmp, b"after").unwrap();
        std::fs::rename(&srt_tmp, &edited_srt).unwrap();
        let sub_tmp = directory.path().join("Film.Swedish.sub.tmp");
        std::fs::write(&sub_tmp, b"sub-after").unwrap();
        std::fs::rename(&sub_tmp, &sub).unwrap();

        let recorder = ReplacementRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                delete: true,
                ..ConvertOptions::default()
            },
            &recorder,
        );
        converter.delete_verified_subtitle_files(&captured);

        assert!(!unchanged_srt.exists());
        assert_eq!(std::fs::read(&edited_srt).unwrap(), b"after");
        assert_eq!(std::fs::read(&idx).unwrap(), b"idx");
        assert_eq!(std::fs::read(&sub).unwrap(), b"sub-after");
        assert_eq!(*recorder.removed.lock().unwrap(), vec![unchanged_srt]);
        assert_eq!(*recorder.delete_failed.lock().unwrap(), vec![edited_srt, sub]);
    }
}

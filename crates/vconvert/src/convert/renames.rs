//! Codec label renames for video convert.
//!
//! Renames files to add missing target-codec labels or strip stale codec and bit-depth labels.
//! Stale-label renames never replace an existing file.
//! Target-codec renames replace a non-input existing file only when `overwrite` is enabled,
//! disposing of the replaced target through Trash or deletion first so indexes and caches stay accurate.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use cli_tools_common::{OverwritePolicy, RenameOutcome};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};

use super::VideoConvert;
use crate::database::Database;
use crate::observer::FilePosition;
use crate::types::ProcessableFile;

impl VideoConvert<'_> {
    /// Process the renames, updating cached paths in `database` and honoring `overwrite`.
    pub(super) fn process_renames(
        &self,
        files: &[ProcessableFile],
        abort_flag: &AtomicBool,
        database: &mut Database,
        lock_store: Option<&ActiveLockStore>,
    ) -> (usize, usize) {
        let start = Instant::now();
        let total = files.len();
        let mut renamed_count = 0;
        let mut failed_count = 0;

        for (index, file) in files.iter().enumerate() {
            if abort_flag.load(Ordering::SeqCst) {
                break;
            }
            let position = FilePosition {
                index: index + 1,
                total,
            };
            self.observer
                .rename_started(position, &file.file.path, &file.output_path, self.options.dry_run);
            if abort_flag.load(Ordering::SeqCst) {
                break;
            }

            if self.options.dry_run {
                renamed_count += 1;
                continue;
            }

            let _guard = if let Some(store) = lock_store {
                match store.try_acquire(&[file.file.path.clone(), file.output_path.clone()], "rename") {
                    Ok(AcquireOutcome::Acquired(guard)) => Some(guard),
                    Ok(AcquireOutcome::AlreadyLocked(holder)) => {
                        self.observer.file_locked(&file.file.path, &holder.tool, holder.pid);
                        continue;
                    }
                    Err(error) => {
                        failed_count += 1;
                        self.observer.rename_failed(&file.file.path, &error);
                        continue;
                    }
                }
            } else {
                None
            };

            let is_stale_label_rename = (!file.info.is_target_codec() && file.file.has_target_codec_label())
                || (!file.info.is_10_bit() && file.file.has_10bit_label());
            let replaces_existing_target = self.options.overwrite
                && !is_stale_label_rename
                && std::fs::symlink_metadata(&file.output_path).is_ok()
                && !cli_tools_common::paths_refer_to_same_entry(&file.file.path, &file.output_path);
            if replaces_existing_target {
                match self.rename_over_existing_target(&file.file.path, &file.output_path) {
                    Ok(()) => {
                        renamed_count += 1;
                        let _ = database.remove_cached_path(&file.output_path);
                        let _ = database.move_cached_path(&file.file.path, &file.output_path);
                    }
                    Err(error) => {
                        failed_count += 1;
                        self.observer.rename_failed(&file.file.path, &error);
                    }
                }
                continue;
            }

            match cli_tools_common::safe_rename(&file.file.path, &file.output_path, OverwritePolicy::Skip) {
                Ok(RenameOutcome::SkippedExisting) => self.observer.rename_skipped_existing(&file.output_path),
                Ok(_) => {
                    renamed_count += 1;
                    self.observer.file_renamed(&file.file.path, &file.output_path);
                    let _ = database.move_cached_path(&file.file.path, &file.output_path);
                }
                Err(error) => {
                    failed_count += 1;
                    self.observer.rename_failed(&file.file.path, &error.into());
                }
            }
        }

        self.observer.renames_finished(renamed_count, total, start.elapsed());
        (renamed_count, failed_count)
    }
}

#[cfg(test)]
mod test_process_renames {
    use super::super::test_helpers::{converter, processable, video_info};
    use super::*;
    use crate::options::ConvertOptions;
    use crate::types::VideoFile;

    #[test]
    fn renames_move_files_to_their_output_names() {
        let directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let mut database = Database::open_in_memory().expect("open db");
        let path = directory.path().join("Movie.mp4");
        std::fs::write(&path, b"video").expect("Failed to write video file");
        let file = processable(&path, "hevc");
        let output = file.output_path.clone();
        let converter = converter(ConvertOptions::default());

        let renamed = converter.process_renames(&[file], &AtomicBool::new(false), &mut database, None);

        assert_eq!(renamed, (1, 0));
        assert!(!path.exists());
        assert!(output.is_file());
    }

    #[test]
    fn dryrun_renames_count_without_moving_files() {
        let directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let mut database = Database::open_in_memory().expect("open db");
        let path = directory.path().join("Movie.mp4");
        std::fs::write(&path, b"video").expect("Failed to write video file");
        let converter = converter(ConvertOptions {
            dry_run: true,
            ..ConvertOptions::default()
        });

        let renamed = converter.process_renames(
            &[processable(&path, "hevc")],
            &AtomicBool::new(false),
            &mut database,
            None,
        );

        assert_eq!(renamed, (1, 0));
        assert!(path.is_file());
    }

    #[test]
    fn a_rename_never_replaces_an_existing_file_without_overwrite() {
        let directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let mut database = Database::open_in_memory().expect("open db");
        let first = directory.path().join("show.x265.mkv");
        let second = directory.path().join("show.av1.mkv");
        let output = directory.path().join("show.mkv");
        std::fs::write(&first, b"FIRST").expect("Failed to write video file");
        std::fs::write(&second, b"SECOND").expect("Failed to write video file");
        let files = [&first, &second].map(|path| {
            ProcessableFile::new(
                VideoFile::new(path, 1024),
                video_info("h264"),
                output.clone(),
                Vec::new(),
            )
        });
        let converter = converter(ConvertOptions::default());

        let renamed = converter.process_renames(&files, &AtomicBool::new(false), &mut database, None);

        assert_eq!(renamed, (1, 0));
        assert_eq!(std::fs::read(&output).expect("output should exist"), b"FIRST");
        assert_eq!(std::fs::read(&second).expect("second file should remain"), b"SECOND");
    }

    #[test]
    fn a_failed_rename_is_counted_separately() {
        let directory = tempfile::tempdir().expect("Failed to create temporary directory");
        let mut database = Database::open_in_memory().expect("open db");
        let missing = directory.path().join("Missing.mp4");
        let converter = converter(ConvertOptions::default());

        assert_eq!(
            converter.process_renames(
                &[processable(&missing, "hevc")],
                &AtomicBool::new(false),
                &mut database,
                None
            ),
            (0, 1)
        );
    }
}

#[cfg(test)]
mod test_rename_events {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use super::super::test_helpers::processable;
    use super::*;
    use crate::observer::ConvertObserver;
    use crate::options::ConvertOptions;

    /// Observer that records completed renames.
    #[derive(Default)]
    struct RenameRecorder {
        renamed: Mutex<Vec<(PathBuf, PathBuf)>>,
    }

    impl ConvertObserver for RenameRecorder {
        fn file_renamed(&self, from: &Path, to: &Path) {
            self.renamed
                .lock()
                .unwrap()
                .push((from.to_path_buf(), to.to_path_buf()));
        }
    }

    #[test]
    fn completed_renames_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let path = directory.path().join("Movie.mp4");
        std::fs::write(&path, b"video").unwrap();
        let file = processable(&path, "hevc");
        let output = file.output_path.clone();
        let recorder = RenameRecorder::default();
        let converter = VideoConvert::new(ConvertOptions::default(), &recorder);

        converter.process_renames(&[file], &AtomicBool::new(false), &mut database, None);

        assert_eq!(*recorder.renamed.lock().unwrap(), vec![(path, output)]);
    }

    #[test]
    fn dry_run_and_skipped_renames_are_not_reported() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let path = directory.path().join("Movie.mp4");
        std::fs::write(&path, b"video").unwrap();
        let file = processable(&path, "hevc");
        std::fs::write(&file.output_path, b"existing").unwrap();
        let recorder = RenameRecorder::default();

        VideoConvert::new(
            ConvertOptions {
                dry_run: true,
                ..ConvertOptions::default()
            },
            &recorder,
        )
        .process_renames(
            std::slice::from_ref(&file),
            &AtomicBool::new(false),
            &mut database,
            None,
        );
        VideoConvert::new(ConvertOptions::default(), &recorder).process_renames(
            &[file],
            &AtomicBool::new(false),
            &mut database,
            None,
        );

        assert_eq!(*recorder.renamed.lock().unwrap(), Vec::new());
    }
}

#[cfg(test)]
mod test_rename_overwrite_disposal {
    use std::path::Path;
    use std::sync::Mutex;

    use super::super::test_helpers::{processable, video_info};
    use super::*;
    use crate::observer::{ConvertObserver, DeleteMethod};
    use crate::options::ConvertOptions;
    use crate::types::VideoFile;

    #[derive(Default)]
    struct DisposalRecorder {
        events: Mutex<Vec<String>>,
    }

    impl ConvertObserver for DisposalRecorder {
        fn deleting(&self, path: &Path, method: DeleteMethod) {
            let name = cli_tools_common::path_to_filename_string(path);
            self.events.lock().unwrap().push(format!("deleting:{method:?}:{name}"));
        }

        fn file_removed(&self, path: &Path) {
            let name = cli_tools_common::path_to_filename_string(path);
            self.events.lock().unwrap().push(format!("removed:{name}"));
        }

        fn file_renamed(&self, from: &Path, to: &Path) {
            let from_name = cli_tools_common::path_to_filename_string(from);
            let to_name = cli_tools_common::path_to_filename_string(to);
            self.events
                .lock()
                .unwrap()
                .push(format!("renamed:{from_name}->{to_name}"));
        }

        fn delete_failed(&self, path: &Path, _error: &anyhow::Error) {
            let name = cli_tools_common::path_to_filename_string(path);
            self.events.lock().unwrap().push(format!("delete_failed:{name}"));
        }
    }

    #[test]
    fn target_codec_rename_with_overwrite_disposes_existing_target_before_renaming() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let source = directory.path().join("Movie.mp4");
        let existing_target = directory.path().join("Movie.x265.mp4");
        std::fs::write(&source, b"new-hevc").unwrap();
        std::fs::write(&existing_target, b"old-target").unwrap();
        database
            .batch_upsert_scanned_files(&[(existing_target.as_path(), &video_info("hevc"))])
            .unwrap();

        let recorder = DisposalRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                overwrite: true,
                delete: true,
                ..ConvertOptions::default()
            },
            &recorder,
        );

        let renamed = converter.process_renames(
            &[processable(&source, "hevc")],
            &AtomicBool::new(false),
            &mut database,
            None,
        );

        assert_eq!(renamed, (1, 0));
        assert!(!source.exists());
        assert_eq!(std::fs::read(&existing_target).unwrap(), b"new-hevc");
        assert_eq!(
            *recorder.events.lock().unwrap(),
            vec![
                "deleting:Delete:Movie.x265.mp4",
                "removed:Movie.x265.mp4",
                "renamed:Movie.mp4->Movie.x265.mp4",
            ]
        );
    }

    #[test]
    fn stale_label_rename_never_overwrites_existing_file_even_with_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let stale = directory.path().join("show.x265.mkv");
        let existing = directory.path().join("show.mkv");
        std::fs::write(&stale, b"stale-h264").unwrap();
        std::fs::write(&existing, b"existing-real").unwrap();
        let file = ProcessableFile::new(
            VideoFile::new(&stale, 10),
            video_info("h264"),
            existing.clone(),
            Vec::new(),
        );
        let recorder = DisposalRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                overwrite: true,
                delete: true,
                ..ConvertOptions::default()
            },
            &recorder,
        );

        let renamed = converter.process_renames(&[file], &AtomicBool::new(false), &mut database, None);

        assert_eq!(renamed, (0, 0));
        assert_eq!(std::fs::read(&existing).unwrap(), b"existing-real");
        assert_eq!(std::fs::read(&stale).unwrap(), b"stale-h264");
        assert!(recorder.events.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_target_codec_rename_with_overwrite_preserves_existing_target_and_cache() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = Database::open_in_memory().unwrap();
        let missing_source = directory.path().join("Movie.mp4");
        let existing_target = directory.path().join("Movie.x265.mp4");
        std::fs::write(&existing_target, b"old-target").unwrap();
        database
            .batch_upsert_scanned_files(&[(existing_target.as_path(), &video_info("hevc"))])
            .unwrap();

        let recorder = DisposalRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                overwrite: true,
                delete: true,
                ..ConvertOptions::default()
            },
            &recorder,
        );

        let renamed = converter.process_renames(
            &[processable(&missing_source, "hevc")],
            &AtomicBool::new(false),
            &mut database,
            None,
        );

        assert_eq!(renamed, (0, 1));
        assert_eq!(
            std::fs::read(&existing_target).expect("existing target should survive failed rename"),
            b"old-target"
        );
        assert!(
            database
                .get_all_scanned_files()
                .unwrap()
                .contains_key(existing_target.to_string_lossy().as_ref()),
            "existing target cache entry should survive failed rename"
        );
        assert!(recorder.events.lock().unwrap().is_empty());
    }

    #[test]
    fn cleanup_failure_after_rename_preserves_backup_and_reports_move() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("Movie.mp4");
        let existing_target = directory.path().join("Movie.x265.mp4");
        std::fs::write(&source, b"new-hevc").unwrap();
        std::fs::write(&existing_target, b"old-target").unwrap();

        let recorder = DisposalRecorder::default();
        let converter = VideoConvert::new(
            ConvertOptions {
                overwrite: true,
                delete: false,
                ..ConvertOptions::default()
            },
            &recorder,
        );

        let mut preserved_backup = None;
        converter
            .rename_over_existing_target_with(&source, &existing_target, |backup, _| {
                preserved_backup = Some(backup.to_path_buf());
                anyhow::bail!("trash unavailable")
            })
            .expect("installed replacement should succeed even when backup disposal fails");

        let backup_path = preserved_backup.expect("backup path should be passed to disposal");
        assert!(!source.exists());
        assert_eq!(std::fs::read(&existing_target).unwrap(), b"new-hevc");
        assert_eq!(std::fs::read(&backup_path).unwrap(), b"old-target");
        assert_eq!(
            *recorder.events.lock().unwrap(),
            vec!["delete_failed:Movie.x265.mp4", "renamed:Movie.mp4->Movie.x265.mp4"]
        );
    }
}

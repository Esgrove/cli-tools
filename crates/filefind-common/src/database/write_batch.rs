//! Public write batch that applies many index changes in one `redb` transaction.
//!
//! [`IndexWriteBatch`] wraps the scoped write session and offers the mutations the daemon derives from journal records
//! and watcher events, such as inserts, deletes by path or MFT reference, and moves.
//! Every commit is an fsync, so a batch of changes costs one instead of one per change.
//! The batch reads through its own transaction, so a change sees the changes applied before it,
//! and it records every applied change as a delta.
//! [`CommittedIndexBatch`] replays the deltas of a committed batch on a [`MemoryIndex`],
//! which brings it to the one revision the commit advanced the index to.

use anyhow::Result;

use super::{BatchInsertError, Database, DatabaseWriteSession, DirectoryMoveOutcome};
use crate::memory_index::MemoryIndex;
use crate::scope::IndexScope;
use crate::types::FileEntry;

/// An open write transaction on the index that collects changes until [`Self::commit`].
///
/// A failed change returns its error without changing the index,
/// and the changes applied before and after it are still committed.
/// Dropping the batch without committing discards every change.
/// Only one write transaction can be open at a time across all processes,
/// so a batch held open keeps every other writer waiting.
pub struct IndexWriteBatch {
    /// The write session holding the open transaction.
    session: DatabaseWriteSession,
    /// The applied changes in order, for replaying on a [`MemoryIndex`].
    deltas: Vec<IndexDelta>,
}

/// The outcome of a committed [`IndexWriteBatch`].
pub struct CommittedIndexBatch {
    /// The index revision the commit advanced to, or `None` when the batch changed nothing.
    revision: Option<u64>,
    /// The committed changes in the order they were applied.
    deltas: Vec<IndexDelta>,
}

/// One change applied by an [`IndexWriteBatch`], in the form [`MemoryIndex`] replays it.
enum IndexDelta {
    UpsertFile(FileEntry),
    UpsertFiles(Vec<FileEntry>),
    DeleteFile(String),
    DeleteSubtree(String),
    DeleteByMftReferences {
        volume_id: i64,
        references: Vec<u64>,
    },
    MoveFile {
        old_path: String,
        new_path: String,
        new_name: String,
        mft_reference: Option<u64>,
    },
    MoveDirectory {
        old_path: String,
        new_path: String,
        new_name: String,
        scope: IndexScope,
    },
    VolumeUsn {
        volume_id: i64,
        usn: i64,
    },
    DriveUsn {
        drive_letter: char,
        usn: i64,
    },
}

impl IndexWriteBatch {
    /// Begin a write batch on `database`, waiting for any other open write transaction to finish.
    ///
    /// # Errors
    /// Returns an error if the write transaction cannot be opened.
    pub(super) fn begin(database: &Database) -> Result<Self> {
        Ok(Self {
            session: database.begin_write_session()?,
            deltas: Vec::new(),
        })
    }

    /// Commit every change of the batch in one transaction, advancing the index revision once.
    ///
    /// A batch that changed nothing commits nothing and leaves the revision as it is.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be committed, which discards every change of the batch.
    pub fn commit(self) -> Result<CommittedIndexBatch> {
        let revision = self.session.commit_if_mutated()?;
        Ok(CommittedIndexBatch {
            revision,
            deltas: self.deltas,
        })
    }

    /// Return whether no change has been applied in this batch.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }

    /// Fetch the entry stored at exactly `path`, including the changes of this batch.
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileEntry>> {
        self.session.get_file_by_path(path)
    }

    /// Find an indexed path by volume and MFT reference, including the changes of this batch.
    ///
    /// # Errors
    /// Returns an error if the index cannot be read.
    pub fn get_path_by_mft_reference(&self, volume_id: i64, reference: u64) -> Result<Option<String>> {
        self.session.get_path_by_mft_reference(volume_id, reference)
    }

    /// Insert or replace a file entry, returning its entry identifier.
    ///
    /// # Errors
    /// Returns an error if `file.volume_id` does not exist or the index cannot be updated.
    pub fn insert_file(&mut self, file: &FileEntry) -> Result<i64> {
        let assigned_id = self.session.insert_file(file)?;
        let mut entry = file.clone();
        entry.id = Some(assigned_id);
        self.deltas.push(IndexDelta::UpsertFile(entry));
        Ok(assigned_id)
    }

    /// Insert file entries one at a time, stopping at the first failed insert.
    ///
    /// The entries inserted before a failure stay in the batch, and the entries after it are not inserted.
    /// Returns the number of inserted entries.
    ///
    /// # Errors
    /// Returns a [`BatchInsertError`] naming the entry that failed.
    pub fn insert_files_until_error(&mut self, files: &[FileEntry]) -> std::result::Result<usize, BatchInsertError> {
        let outcome = self.session.insert_files_until_error(files);
        if let Some(inserted) = files.get(..outcome.inserted)
            && !inserted.is_empty()
        {
            self.deltas.push(IndexDelta::UpsertFiles(inserted.to_vec()));
        }
        outcome.failure.map_or(Ok(outcome.inserted), Err)
    }

    /// Delete the entry stored at exactly `path`, returning whether an entry was removed.
    ///
    /// # Errors
    /// Returns an error if the index cannot be updated.
    pub fn delete_file_by_path(&mut self, path: &str) -> Result<bool> {
        let deleted = self.session.delete_file_by_path(path)?;
        if deleted {
            self.deltas.push(IndexDelta::DeleteFile(path.to_string()));
        }
        Ok(deleted)
    }

    /// Delete the entry at `path` and every entry under it, returning the number of deleted entries.
    ///
    /// # Errors
    /// Returns an error if the index cannot be updated.
    pub fn delete_files_under_path(&mut self, path: &str) -> Result<usize> {
        let deleted = self.session.delete_files_under_path(path)?;
        if deleted > 0 {
            self.deltas.push(IndexDelta::DeleteSubtree(path.to_string()));
        }
        Ok(deleted)
    }

    /// Delete the entries of `volume_id` stored under any of `mft_references`,
    /// returning the number of deleted entries.
    ///
    /// # Errors
    /// Returns an error if the index cannot be updated.
    pub fn delete_files_by_mft_references(&mut self, volume_id: i64, mft_references: &[u64]) -> Result<usize> {
        let deleted = self.session.delete_files_by_mft_references(volume_id, mft_references)?;
        if deleted > 0 {
            self.deltas.push(IndexDelta::DeleteByMftReferences {
                volume_id,
                references: mft_references.to_vec(),
            });
        }
        Ok(deleted)
    }

    /// Move a file entry to `new_path`, replacing any entry stored there, and store `mft_reference` on it.
    ///
    /// Returns false without changing the index if no entry is stored at `old_path`.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume or the index cannot be updated.
    pub fn reconcile_moved_file(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        mft_reference: Option<u64>,
    ) -> Result<bool> {
        let moved = self
            .session
            .reconcile_moved_file(old_path, new_path, new_name, true, mft_reference)?;
        if moved {
            self.deltas.push(IndexDelta::MoveFile {
                old_path: old_path.to_string(),
                new_path: new_path.to_string(),
                new_name: new_name.to_string(),
                mft_reference,
            });
        }
        Ok(moved)
    }

    /// Replace stale destination entries, rebase a directory subtree, update volume ownership,
    /// and prune the rebased descendants that `scope` excludes.
    ///
    /// # Errors
    /// Returns an error if the destination is not inside an indexed volume or the index cannot be updated.
    pub fn reconcile_moved_directory_in_scope(
        &mut self,
        old_path: &str,
        new_path: &str,
        new_name: &str,
        scope: &IndexScope,
    ) -> Result<DirectoryMoveOutcome> {
        let outcome = self
            .session
            .reconcile_moved_directory_in_scope(old_path, new_path, new_name, scope)?;
        if outcome.moved > 0 || outcome.pruned > 0 {
            self.deltas.push(IndexDelta::MoveDirectory {
                old_path: old_path.to_string(),
                new_path: new_path.to_string(),
                new_name: new_name.to_string(),
                scope: scope.clone(),
            });
        }
        Ok(outcome)
    }

    /// Update the last USN value of one volume, returning whether the volume exists.
    ///
    /// # Errors
    /// Returns an error if the index cannot be updated.
    pub fn update_volume_usn(&mut self, volume_id: i64, usn: i64) -> Result<bool> {
        let updated = self.session.update_volume_usn(volume_id, usn)?;
        if updated {
            self.deltas.push(IndexDelta::VolumeUsn { volume_id, usn });
        }
        Ok(updated)
    }

    /// Update the last USN value of the volumes mounted at `drive_letter`,
    /// returning whether at least one volume was updated.
    ///
    /// # Errors
    /// Returns an error if the index cannot be updated.
    pub fn update_volume_usn_by_drive(&mut self, drive_letter: char, usn: i64) -> Result<bool> {
        let updated = self.session.update_volume_usn_by_drive(drive_letter, usn)?;
        if updated {
            self.deltas.push(IndexDelta::DriveUsn { drive_letter, usn });
        }
        Ok(updated)
    }
}

impl CommittedIndexBatch {
    /// The index revision the commit advanced to, or `None` when the batch changed nothing.
    #[must_use]
    pub const fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// Replay the committed changes on `index` in the order they were applied.
    ///
    /// An index that held the committed state before the batch holds the committed state after it.
    /// The caller sets the durable revision of `index` to [`Self::revision`].
    pub fn apply_to(&self, index: &mut MemoryIndex) {
        for delta in &self.deltas {
            delta.apply_to(index);
        }
    }
}

impl IndexDelta {
    /// Apply this change to `index`.
    fn apply_to(&self, index: &mut MemoryIndex) {
        match self {
            Self::UpsertFile(entry) => index.upsert_file(entry),
            Self::UpsertFiles(entries) => index.upsert_files(entries),
            Self::DeleteFile(path) => {
                index.delete_file_by_path(path);
            }
            Self::DeleteSubtree(path) => {
                index.delete_files_under_path(path);
            }
            Self::DeleteByMftReferences { volume_id, references } => {
                index.delete_files_by_mft_references(*volume_id, references);
            }
            Self::MoveFile {
                old_path,
                new_path,
                new_name,
                mft_reference,
            } => {
                index.reconcile_moved_file(old_path, new_path, new_name, true, *mft_reference);
            }
            Self::MoveDirectory {
                old_path,
                new_path,
                new_name,
                scope,
            } => {
                index.reconcile_moved_directory_in_scope(old_path, new_path, new_name, scope);
            }
            Self::VolumeUsn { volume_id, usn } => {
                index.update_volume_usn(*volume_id, *usn);
            }
            Self::DriveUsn { drive_letter, usn } => {
                index.update_volume_usn_by_drive(*drive_letter, *usn);
            }
        }
    }
}

#[cfg(test)]
mod test_write_batch_equivalence {
    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    /// The identifier of the one volume of the seeded index.
    const VOLUME: i64 = 1;

    /// MFT references the equivalence checks look up, covering every reference the tests use.
    const CHECKED_REFERENCES: std::ops::RangeInclusive<u64> = 1..=60;

    /// One index change, applied through a `Database` call of its own or through a write batch.
    enum Step {
        Insert(FileEntry),
        InsertMany(Vec<FileEntry>),
        DeleteFile(&'static str),
        DeleteSubtree(&'static str),
        DeleteReference(u64),
        MoveFile {
            from: &'static str,
            to: &'static str,
            reference: Option<u64>,
        },
        MoveDirectory {
            from: &'static str,
            to: &'static str,
        },
        Bookmark(i64),
    }

    /// Everything the index stores that a query can observe.
    #[derive(Debug, PartialEq, Eq)]
    struct IndexState {
        /// Every file row in path order, with its entry identifier.
        files: Vec<FileEntry>,
        /// The USN bookmark of every volume.
        bookmarks: Vec<Option<i64>>,
        /// The path the MFT index returns for each checked reference.
        paths_by_reference: Vec<Option<String>>,
        /// The path the folded path index returns for the uppercase spelling of each file path.
        paths_ignoring_case: Vec<Option<String>>,
    }

    /// The outcome of applying a list of steps in one write batch.
    struct BatchRun {
        /// The database the batch was committed to.
        database: Database,
        /// The result of every step, in order.
        outcomes: Vec<Result<String, String>>,
        /// The index revision before the batch.
        revision_before: u64,
        /// The committed batch.
        committed: CommittedIndexBatch,
        /// An in-memory index loaded before the batch, with the committed changes replayed on it.
        memory: MemoryIndex,
    }

    /// The scope of the test index, which excludes every `Cache` directory.
    fn scope() -> IndexScope {
        IndexScope::new(vec!["C:\\Media".into()], vec!["Cache".into()], Vec::new())
    }

    /// A file entry on `volume_id` with an MFT reference.
    fn file(volume_id: i64, path: &str, reference: u64) -> FileEntry {
        let mut entry = FileEntry::new(volume_id, name_of(path).to_string(), path.to_string(), false);
        entry.mft_reference = Some(reference);
        entry.size = reference * 100;
        entry
    }

    /// A directory entry on `volume_id` with an MFT reference.
    fn directory(volume_id: i64, path: &str, reference: u64) -> FileEntry {
        let mut entry = FileEntry::new(volume_id, name_of(path).to_string(), path.to_string(), true);
        entry.mft_reference = Some(reference);
        entry
    }

    /// The final component of a backslash separated path.
    fn name_of(path: &str) -> &str {
        path.rsplit('\\').next().unwrap()
    }

    /// An in-memory index of drive C with a small media library.
    fn seeded_database() -> Database {
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("SEED".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        assert_eq!(volume_id, VOLUME);
        for entry in [
            directory(VOLUME, "C:\\Media", 1),
            directory(VOLUME, "C:\\Media\\Shows", 2),
            file(VOLUME, "C:\\Media\\Shows\\a.mkv", 10),
            file(VOLUME, "C:\\Media\\Shows\\b.mkv", 11),
            directory(VOLUME, "C:\\Media\\Shows\\Extras", 3),
            file(VOLUME, "C:\\Media\\Shows\\Extras\\clip.mkv", 12),
            directory(VOLUME, "C:\\Media\\Shows\\Cache", 4),
            file(VOLUME, "C:\\Media\\Shows\\Cache\\thumb.bin", 13),
            directory(VOLUME, "C:\\Media\\Movies", 5),
            file(VOLUME, "C:\\Media\\Movies\\film.mkv", 14),
            file(VOLUME, "C:\\Media\\old.txt", 15),
        ] {
            database.insert_file(&entry).unwrap();
        }
        database
    }

    /// Describe the result of one step so the two ways of applying it can be compared.
    fn outcome<T: std::fmt::Debug, E: std::fmt::Display>(result: std::result::Result<T, E>) -> Result<String, String> {
        match result {
            Ok(value) => Ok(format!("{value:?}")),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Apply `steps` with one `Database` call and one committed transaction per step.
    fn apply_per_change(database: &Database, steps: &[Step]) -> Vec<Result<String, String>> {
        steps
            .iter()
            .map(|step| match step {
                Step::Insert(entry) => outcome(database.insert_file(entry)),
                Step::InsertMany(entries) => outcome(
                    database
                        .insert_files_until_error(entries)
                        .map_err(|failure| failure.error),
                ),
                Step::DeleteFile(path) => outcome(database.delete_file_by_path(path)),
                Step::DeleteSubtree(path) => outcome(database.delete_files_under_path(path)),
                Step::DeleteReference(reference) => {
                    outcome(database.delete_files_by_mft_references(VOLUME, &[*reference]))
                }
                Step::MoveFile { from, to, reference } => {
                    outcome(database.reconcile_moved_file(from, to, name_of(to), true, *reference))
                }
                Step::MoveDirectory { from, to } => {
                    outcome(database.reconcile_moved_directory_in_scope(from, to, name_of(to), &scope()))
                }
                Step::Bookmark(usn) => outcome(database.update_volume_usn_by_drive('C', *usn)),
            })
            .collect()
    }

    /// Apply `steps` in one write batch on a freshly seeded index and commit it.
    fn apply_as_batch(steps: &[Step]) -> BatchRun {
        let database = seeded_database();
        let mut memory = MemoryIndex::load_from_database(&database).unwrap();
        let revision_before = database.index_revision().unwrap();
        let mut batch = database.begin_write_batch().unwrap();
        let outcomes = steps
            .iter()
            .map(|step| match step {
                Step::Insert(entry) => outcome(batch.insert_file(entry)),
                Step::InsertMany(entries) => {
                    outcome(batch.insert_files_until_error(entries).map_err(|failure| failure.error))
                }
                Step::DeleteFile(path) => outcome(batch.delete_file_by_path(path)),
                Step::DeleteSubtree(path) => outcome(batch.delete_files_under_path(path)),
                Step::DeleteReference(reference) => {
                    outcome(batch.delete_files_by_mft_references(VOLUME, &[*reference]))
                }
                Step::MoveFile { from, to, reference } => {
                    outcome(batch.reconcile_moved_file(from, to, name_of(to), *reference))
                }
                Step::MoveDirectory { from, to } => {
                    outcome(batch.reconcile_moved_directory_in_scope(from, to, name_of(to), &scope()))
                }
                Step::Bookmark(usn) => outcome(batch.update_volume_usn_by_drive('C', *usn)),
            })
            .collect();
        let committed = batch.commit().unwrap();
        committed.apply_to(&mut memory);
        BatchRun {
            database,
            outcomes,
            revision_before,
            committed,
            memory,
        }
    }

    /// Read everything a query can observe from `database`.
    fn index_state(database: &Database) -> IndexState {
        let files = database.get_all_files().unwrap();
        let bookmarks = database
            .get_all_volumes()
            .unwrap()
            .into_iter()
            .map(|volume| volume.last_usn)
            .collect();
        let paths_by_reference = CHECKED_REFERENCES
            .map(|reference| database.get_path_by_mft_reference(VOLUME, reference).unwrap())
            .collect();
        let paths_ignoring_case = files
            .iter()
            .map(|entry| {
                database
                    .get_file_by_path_ignoring_case(&entry.full_path.to_uppercase())
                    .unwrap()
                    .map(|found| found.full_path)
            })
            .collect();
        IndexState {
            files,
            bookmarks,
            paths_by_reference,
            paths_ignoring_case,
        }
    }

    /// Every indexed path of `database` in path order.
    fn indexed_paths(database: &Database) -> Vec<String> {
        database
            .get_all_files()
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    /// The entries of `memory` at the paths of `files`, without the entry identifiers,
    /// which the in-memory index does not learn for entries inserted several at a time.
    fn memory_entries(memory: &MemoryIndex, files: &[FileEntry]) -> Vec<Option<FileEntry>> {
        files
            .iter()
            .map(|entry| {
                memory.get_file_by_path(&entry.full_path).map(|mut found| {
                    found.id = None;
                    found
                })
            })
            .collect()
    }

    /// Apply `steps` per change and as one batch, and check that both leave the same index.
    ///
    /// Returns the batch run for further checks.
    fn assert_equivalent(steps: &[Step]) -> BatchRun {
        let per_change = seeded_database();
        let per_change_outcomes = apply_per_change(&per_change, steps);
        let run = apply_as_batch(steps);

        assert_eq!(run.outcomes, per_change_outcomes, "every step has the same result");
        let state = index_state(&run.database);
        assert_eq!(state, index_state(&per_change), "both ways leave the same index");

        let reloaded = MemoryIndex::load_from_database(&run.database).unwrap();
        assert_eq!(run.memory.len(), state.files.len());
        assert_eq!(
            memory_entries(&run.memory, &state.files),
            memory_entries(&reloaded, &state.files),
            "the replayed in-memory index matches a fresh load"
        );
        let memory_bookmarks: Vec<Option<i64>> = run
            .memory
            .get_all_volumes()
            .into_iter()
            .map(|volume| volume.last_usn)
            .collect();
        assert_eq!(memory_bookmarks, state.bookmarks);
        run
    }

    #[test]
    fn file_changes_match_per_change_writes_and_advance_the_revision_once() {
        let mut grown = file(VOLUME, "C:\\Media\\Shows\\a.mkv", 10);
        grown.size = 123_456;
        let steps = [
            Step::Insert(file(VOLUME, "C:\\Media\\Shows\\c.part", 20)),
            Step::Insert(grown),
            Step::MoveFile {
                from: "C:\\Media\\Shows\\c.part",
                to: "C:\\Media\\Shows\\c.mkv",
                reference: Some(20),
            },
            Step::MoveFile {
                from: "C:\\Media\\Shows\\b.mkv",
                to: "C:\\Media\\Movies\\film.mkv",
                reference: Some(11),
            },
            Step::MoveFile {
                from: "C:\\Media\\missing.mkv",
                to: "C:\\Media\\found.mkv",
                reference: None,
            },
            Step::DeleteFile("C:\\Media\\old.txt"),
            Step::DeleteFile("C:\\Media\\old.txt"),
            Step::DeleteReference(12),
            Step::DeleteReference(59),
            Step::Insert(file(VOLUME, "C:\\Media\\reused.mkv", 12)),
            Step::Bookmark(4_096),
        ];

        let run = assert_equivalent(&steps);

        assert_eq!(run.committed.revision(), Some(run.revision_before + 1));
        assert_eq!(run.database.index_revision().unwrap(), run.revision_before + 1);
        let paths = indexed_paths(&run.database);
        assert!(paths.contains(&"C:\\Media\\Shows\\c.mkv".to_string()));
        assert!(paths.contains(&"C:\\Media\\reused.mkv".to_string()));
        assert!(!paths.contains(&"C:\\Media\\Shows\\b.mkv".to_string()));
        assert!(!paths.contains(&"C:\\Media\\old.txt".to_string()));
    }

    #[test]
    fn a_failing_change_keeps_the_changes_before_and_after_it() {
        let steps = [
            Step::Insert(file(VOLUME, "C:\\Media\\first.mkv", 20)),
            Step::Insert(file(99, "C:\\Media\\orphan.mkv", 21)),
            Step::MoveFile {
                from: "C:\\Media\\old.txt",
                to: "X:\\Elsewhere\\old.txt",
                reference: None,
            },
            Step::MoveDirectory {
                from: "C:\\Media\\Movies",
                to: "X:\\Elsewhere\\Movies",
            },
            Step::InsertMany(vec![
                file(VOLUME, "C:\\Media\\walked_1.mkv", 22),
                file(VOLUME, "C:\\Media\\walked_2.mkv", 23),
                file(99, "C:\\Media\\walked_3.mkv", 24),
                file(VOLUME, "C:\\Media\\walked_4.mkv", 25),
            ]),
            Step::DeleteFile("C:\\Media\\Shows\\a.mkv"),
            Step::Insert(file(VOLUME, "C:\\Media\\last.mkv", 26)),
        ];

        let run = assert_equivalent(&steps);

        let failed: Vec<bool> = run.outcomes.iter().map(Result::is_err).collect();
        assert_eq!(failed, [false, true, true, true, true, false, false]);
        let paths = indexed_paths(&run.database);
        for kept in [
            "C:\\Media\\first.mkv",
            "C:\\Media\\last.mkv",
            "C:\\Media\\walked_1.mkv",
            "C:\\Media\\walked_2.mkv",
            "C:\\Media\\old.txt",
            "C:\\Media\\Movies\\film.mkv",
        ] {
            assert!(paths.contains(&kept.to_string()), "{kept} is indexed");
        }
        for missing in [
            "C:\\Media\\orphan.mkv",
            "C:\\Media\\walked_3.mkv",
            "C:\\Media\\walked_4.mkv",
            "C:\\Media\\Shows\\a.mkv",
        ] {
            assert!(!paths.contains(&missing.to_string()), "{missing} is not indexed");
        }
        assert_eq!(run.committed.revision(), Some(run.revision_before + 1));
    }

    #[test]
    fn directory_renames_match_per_change_writes() {
        let steps = [
            Step::MoveDirectory {
                from: "C:\\Media\\Shows",
                to: "C:\\Media\\Series",
            },
            Step::Insert(file(VOLUME, "C:\\Media\\Series\\new.mkv", 20)),
            Step::MoveFile {
                from: "C:\\Media\\Series\\a.mkv",
                to: "C:\\Media\\Series\\Extras\\a.mkv",
                reference: Some(10),
            },
            Step::MoveDirectory {
                from: "C:\\Media\\Series\\Extras",
                to: "C:\\Media\\Movies\\Extras",
            },
            Step::MoveDirectory {
                from: "C:\\Media\\Series",
                to: "C:\\Media\\Movies",
            },
            Step::MoveDirectory {
                from: "C:\\Media\\Nowhere",
                to: "C:\\Media\\Somewhere",
            },
        ];

        let run = assert_equivalent(&steps);

        let first_rename = DirectoryMoveOutcome {
            moved: 5,
            pruned: 2,
            pruned_directories: vec!["C:\\Media\\Series\\Cache".into()],
        };
        assert_eq!(
            run.outcomes.first(),
            Some(&Ok(format!("{first_rename:?}"))),
            "the first rename prunes the excluded cache directory"
        );
        assert_eq!(
            indexed_paths(&run.database),
            [
                "C:\\Media",
                "C:\\Media\\Movies",
                "C:\\Media\\Movies\\b.mkv",
                "C:\\Media\\Movies\\new.mkv",
                "C:\\Media\\old.txt",
            ]
        );
    }

    #[test]
    fn subtree_deletes_match_per_change_writes() {
        let steps = [
            Step::DeleteSubtree("C:\\Media\\Shows\\Extras"),
            Step::DeleteSubtree("C:\\Media\\Shows\\Extras"),
            Step::Insert(directory(VOLUME, "C:\\Media\\Shows\\Extras", 30)),
            Step::Insert(file(VOLUME, "C:\\Media\\Shows\\Extras\\again.mkv", 12)),
            Step::DeleteSubtree("C:\\Media\\Shows"),
            Step::DeleteReference(10),
            Step::Insert(file(VOLUME, "C:\\Media\\Shows.mkv", 31)),
            Step::DeleteSubtree("C:\\Media\\Movies"),
        ];

        let run = assert_equivalent(&steps);

        assert_eq!(
            indexed_paths(&run.database),
            ["C:\\Media", "C:\\Media\\Shows.mkv", "C:\\Media\\old.txt"]
        );
    }

    #[test]
    fn reads_inside_a_batch_see_its_uncommitted_changes() {
        let database = seeded_database();
        let mut batch = database.begin_write_batch().unwrap();
        assert!(batch.is_empty());

        batch.insert_file(&file(VOLUME, "C:\\Media\\new.part", 40)).unwrap();
        assert!(!batch.is_empty());
        assert_eq!(
            batch.get_path_by_mft_reference(VOLUME, 40).unwrap().as_deref(),
            Some("C:\\Media\\new.part")
        );
        batch
            .reconcile_moved_file("C:\\Media\\new.part", "C:\\Media\\new.mkv", "new.mkv", Some(40))
            .unwrap();
        assert_eq!(
            batch.get_path_by_mft_reference(VOLUME, 40).unwrap().as_deref(),
            Some("C:\\Media\\new.mkv")
        );
        assert!(batch.get_file_by_path("C:\\Media\\new.part").unwrap().is_none());
        assert_eq!(
            batch.get_file_by_path("C:\\Media\\new.mkv").unwrap().unwrap().name,
            "new.mkv"
        );
        batch.delete_files_under_path("C:\\Media\\Movies").unwrap();
        assert_eq!(batch.get_path_by_mft_reference(VOLUME, 14).unwrap(), None);

        batch.commit().unwrap();
        assert_eq!(
            database.get_path_by_mft_reference(VOLUME, 40).unwrap().as_deref(),
            Some("C:\\Media\\new.mkv")
        );
        assert_eq!(database.get_path_by_mft_reference(VOLUME, 14).unwrap(), None);
    }

    #[test]
    fn subtree_changes_select_the_same_entries_in_memory_for_every_spelling() {
        let run = assert_equivalent(&[
            Step::DeleteSubtree("C:/Media/Shows"),
            Step::Insert(file(VOLUME, "C:\\Media\\again.mkv", 40)),
        ]);
        assert!(
            indexed_paths(&run.database)
                .iter()
                .all(|path| !path.starts_with("C:\\Media\\Shows"))
        );

        let run = assert_equivalent(&[Step::MoveDirectory {
            from: "C:\\Media\\Movies",
            to: "C:/Media/Shows",
        }]);
        assert!(indexed_paths(&run.database).contains(&"C:/Media/Shows\\film.mkv".to_string()));
        assert!(!indexed_paths(&run.database).contains(&"C:\\Media\\Shows\\a.mkv".to_string()));

        // A source is found only in its stored spelling.
        let run = assert_equivalent(&[Step::MoveDirectory {
            from: "C:/Media/Shows",
            to: "C:\\Media\\Other",
        }]);
        assert!(run.committed.revision().is_none());

        // A prefix with a trailing separator names only an entry that is stored with it.
        let run = assert_equivalent(&[
            Step::Insert(directory(VOLUME, "D:\\", 41)),
            Step::Insert(file(VOLUME, "D:\\kept.mkv", 42)),
            Step::DeleteSubtree("D:\\"),
        ]);
        let paths = indexed_paths(&run.database);
        assert!(paths.contains(&"D:\\kept.mkv".to_string()));
        assert!(!paths.contains(&"D:\\".to_string()));
    }

    #[test]
    fn a_batch_that_changes_nothing_commits_nothing() {
        let database = seeded_database();
        let revision = database.index_revision().unwrap();
        let before = index_state(&database);

        let mut batch = database.begin_write_batch().unwrap();
        assert_eq!(batch.delete_files_by_mft_references(VOLUME, &[59]).unwrap(), 0);
        assert!(!batch.delete_file_by_path("C:\\Media\\missing.mkv").unwrap());
        assert_eq!(batch.delete_files_under_path("C:\\Missing").unwrap(), 0);
        assert_eq!(batch.insert_files_until_error(&[]).unwrap(), 0);
        assert!(!batch.update_volume_usn_by_drive('Q', 7).unwrap());
        assert!(batch.is_empty());
        let committed = batch.commit().unwrap();

        assert_eq!(committed.revision(), None);
        assert_eq!(database.index_revision().unwrap(), revision);
        assert_eq!(index_state(&database), before);
    }

    #[test]
    fn a_dropped_batch_discards_its_changes() {
        let database = seeded_database();
        let revision = database.index_revision().unwrap();
        let before = index_state(&database);

        let mut batch = database.begin_write_batch().unwrap();
        batch.insert_file(&file(VOLUME, "C:\\Media\\dropped.mkv", 41)).unwrap();
        batch.delete_files_under_path("C:\\Media\\Shows").unwrap();
        drop(batch);

        assert_eq!(database.index_revision().unwrap(), revision);
        assert_eq!(index_state(&database), before);
        database.insert_file(&file(VOLUME, "C:\\Media\\after.mkv", 42)).unwrap();
        assert_eq!(database.index_revision().unwrap(), revision + 1);
    }
}

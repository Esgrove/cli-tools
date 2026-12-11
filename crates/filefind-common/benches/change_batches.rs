//! Criterion benchmarks for applying a batch of journal style changes to a file-backed index.
//!
//! Applies about 1000 generated creates, renames, and deletes by MFT reference to an index of 100 000 entries,
//! committing each change in its own transaction like a series of `Database` calls,
//! and committing all of them in one `IndexWriteBatch` like the daemon does for one journal poll.
//! Both variants keep a `MemoryIndex` in step with the database, as the daemon does.
//! The changes of one iteration cancel out, so every iteration starts from the same index.

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use filefind_common::database::Database;
use filefind_common::memory_index::MemoryIndex;
use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
use tempfile::TempDir;

/// Entries in the index before the changes are applied.
const INDEX_SIZE: usize = 100_000;

/// Files created, and deleted again, per iteration.
const CREATED_FILES: usize = 400;

/// Created files that are renamed before they are deleted.
const RENAMED_FILES: usize = 200;

/// Changes applied per iteration.
const CHANGE_COUNT: usize = 2 * CREATED_FILES + RENAMED_FILES;

/// Directories the indexed and the created files are spread over.
const DIRECTORY_COUNT: usize = 100;

/// First MFT reference of the created files, above the references of the indexed entries.
const FIRST_CREATED_REFERENCE: u64 = 1_000_000;

/// A temporary file-backed index with the in-memory index that follows it.
struct BenchIndex {
    /// Temporary directory owning the database file.
    _directory: TempDir,
    /// The file-backed index database.
    database: Database,
    /// The in-memory index kept in step with the database.
    memory: MemoryIndex,
    /// The volume every entry belongs to.
    volume_id: i64,
}

/// One generated change, in the form the daemon derives from a journal record.
enum Change {
    /// A created file.
    Create(FileEntry),
    /// A file renamed inside its directory.
    Rename {
        /// Path before the rename.
        old_path: String,
        /// Path after the rename.
        new_path: String,
        /// Name after the rename.
        new_name: String,
        /// MFT reference of the file.
        reference: u64,
    },
    /// A file deleted by its MFT reference.
    Delete {
        /// MFT reference of the file.
        reference: u64,
    },
}

impl BenchIndex {
    /// Create a file-backed index of `INDEX_SIZE` entries and load the in-memory index from it.
    fn new() -> Self {
        let directory = TempDir::new().expect("create temp directory");
        let mut database = Database::open(&directory.path().join("filefind.redb")).expect("create database");
        let volume = IndexedVolume::new("BENCH".into(), "C:".into(), VolumeType::Ntfs);
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        let entries: Vec<FileEntry> = (0..INDEX_SIZE)
            .map(|index| {
                let name = format!("indexed_{index:08}.mkv");
                let mut entry = FileEntry::new(
                    volume_id,
                    name.clone(),
                    format!("{}\\{name}", directory_of(index)),
                    false,
                );
                entry.mft_reference = Some(index as u64 + 1);
                entry
            })
            .collect();
        database.insert_files_batch(&entries).expect("insert files");
        let memory = MemoryIndex::load_from_database(&database).expect("load memory index");
        Self {
            _directory: directory,
            database,
            memory,
            volume_id,
        }
    }

    /// The changes of one iteration: every file is created, some are renamed, and every file is deleted.
    fn changes(&self) -> Vec<Change> {
        let mut changes = Vec::with_capacity(CHANGE_COUNT);
        for index in 0..CREATED_FILES {
            let name = format!("created_{index:05}.part");
            let mut entry = FileEntry::new(
                self.volume_id,
                name.clone(),
                format!("{}\\{name}", directory_of(index)),
                false,
            );
            entry.mft_reference = Some(created_reference(index));
            changes.push(Change::Create(entry));
        }
        for index in 0..RENAMED_FILES {
            let new_name = format!("created_{index:05}.mkv");
            changes.push(Change::Rename {
                old_path: format!("{}\\created_{index:05}.part", directory_of(index)),
                new_path: format!("{}\\{new_name}", directory_of(index)),
                new_name,
                reference: created_reference(index),
            });
        }
        for index in 0..CREATED_FILES {
            changes.push(Change::Delete {
                reference: created_reference(index),
            });
        }
        changes
    }

    /// Apply `changes` with one committed transaction and one in-memory update per change.
    fn apply_per_change(&mut self, changes: &[Change]) -> usize {
        let mut applied = 0usize;
        for change in changes {
            match change {
                Change::Create(entry) => {
                    let mut entry = entry.clone();
                    entry.id = Some(self.database.insert_file(&entry).expect("insert file"));
                    self.memory.upsert_file(&entry);
                    applied += 1;
                }
                Change::Rename {
                    old_path,
                    new_path,
                    new_name,
                    reference,
                } => {
                    let moved = self
                        .database
                        .reconcile_moved_file(old_path, new_path, new_name, true, Some(*reference))
                        .expect("move file");
                    if moved {
                        self.memory
                            .reconcile_moved_file(old_path, new_path, new_name, true, Some(*reference));
                        applied += 1;
                    }
                }
                Change::Delete { reference } => {
                    let deleted = self
                        .database
                        .delete_files_by_mft_references(self.volume_id, &[*reference])
                        .expect("delete file");
                    if deleted > 0 {
                        self.memory
                            .delete_files_by_mft_references(self.volume_id, &[*reference]);
                        applied += 1;
                    }
                }
            }
        }
        applied
    }

    /// Apply `changes` in one write batch, with one commit and one in-memory update for all of them.
    fn apply_as_one_batch(&mut self, changes: &[Change]) -> usize {
        let mut applied = 0usize;
        let mut batch = self.database.begin_write_batch().expect("begin write batch");
        for change in changes {
            match change {
                Change::Create(entry) => {
                    batch.insert_file(entry).expect("insert file");
                    applied += 1;
                }
                Change::Rename {
                    old_path,
                    new_path,
                    new_name,
                    reference,
                } => {
                    if batch
                        .reconcile_moved_file(old_path, new_path, new_name, Some(*reference))
                        .expect("move file")
                    {
                        applied += 1;
                    }
                }
                Change::Delete { reference } => {
                    let deleted = batch
                        .delete_files_by_mft_references(self.volume_id, &[*reference])
                        .expect("delete file");
                    if deleted > 0 {
                        applied += 1;
                    }
                }
            }
        }
        batch.commit().expect("commit write batch").apply_to(&mut self.memory);
        applied
    }
}

/// Benchmark the generated changes committed one at a time and as one batch.
fn bench_journal_changes(c: &mut Criterion) {
    let mut index = BenchIndex::new();
    let changes = index.changes();

    let mut group = c.benchmark_group("change_batches/journal_changes");
    group.throughput(Throughput::Elements(CHANGE_COUNT as u64));
    group.sample_size(10);
    group.bench_function("per_change", |bencher| {
        bencher.iter(|| {
            let applied = index.apply_per_change(&changes);
            assert_eq!(applied, CHANGE_COUNT, "every change should apply");
            black_box(applied)
        });
    });
    group.bench_function("one_batch", |bencher| {
        bencher.iter(|| {
            let applied = index.apply_as_one_batch(&changes);
            assert_eq!(applied, CHANGE_COUNT, "every change should apply");
            black_box(applied)
        });
    });
    group.finish();
}

/// Directory of generated file `index`.
fn directory_of(index: usize) -> String {
    format!("C:\\Library\\Show {:03}", index % DIRECTORY_COUNT)
}

/// MFT reference of created file `index`.
const fn created_reference(index: usize) -> u64 {
    FIRST_CREATED_REFERENCE + index as u64
}

criterion_group!(benches, bench_journal_changes);
criterion_main!(benches);

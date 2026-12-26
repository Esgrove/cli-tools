//! Criterion benchmarks for applying tool path changes to the index.
//!
//! Applies generated renames inside one of ten configured roots through `IndexUpdater`,
//! for files that are not indexed, for indexed files, and for files that miss an index of 100 000 other entries,
//! and generated files that a copy created.
//! Some roots do not exist, like offline drives, and a change must never need to resolve them.
//! The unindexed case falls through to the alias lookup, which was the most expensive path.

use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};

use cli_tools_common::PathChange;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use filefind_common::{Config, Database, FileEntry, IndexUpdater, IndexedVolume, VolumeType};
use tempfile::TempDir;

/// Changes applied per benchmark iteration.
const CHANGE_COUNT: usize = 1000;

/// Configured roots, of which the first one holds the changed files.
const ROOT_COUNT: usize = 10;

/// Configured roots that do not exist, standing in for offline drives.
const MISSING_ROOT_COUNT: usize = 3;

/// Entries in the index that the missed renames have to be told apart from.
const LARGE_INDEX_SIZE: usize = 100_000;

/// Changes applied per iteration against the large index.
const MISSED_CHANGE_COUNT: usize = 100;

/// A temporary index with its configured roots.
struct BenchIndex {
    /// Temporary directory owning the database and the roots.
    directory: TempDir,
    /// Updater opened on the temporary database with the configured roots.
    updater: IndexUpdater,
    /// Root holding the changed files.
    changed_root: PathBuf,
}

impl BenchIndex {
    /// Create the roots and an empty index, and open an updater on it.
    fn new() -> Self {
        let directory = TempDir::new().expect("create temp directory");
        let roots: Vec<PathBuf> = (0..ROOT_COUNT)
            .map(|index| directory.path().join(format!("root_{index}")))
            .collect();
        for root in roots.iter().take(ROOT_COUNT - MISSING_ROOT_COUNT) {
            fs::create_dir_all(root).expect("create root");
        }
        let changed_root = roots.first().expect("roots").clone();

        let database_path = directory.path().join("filefind.redb");
        let database = Database::open(&database_path).expect("create database");
        drop(database);
        let mut config = Config::default();
        config.daemon.paths = roots.iter().map(|root| root.to_string_lossy().into_owned()).collect();
        config.daemon.database_path = Some(database_path);
        let updater = IndexUpdater::open_with_config(&config)
            .expect("open index")
            .expect("index exists");
        Self {
            directory,
            updater,
            changed_root,
        }
    }

    /// Path of generated file `index` with the given name prefix in the changed root.
    fn file(&self, prefix: &str, index: usize) -> PathBuf {
        self.changed_root.join(format!("{prefix}_{index}.mkv"))
    }

    /// Renames of every generated file from the `from` prefix to the `to` prefix.
    fn renames(&self, from: &str, to: &str) -> Vec<PathChange> {
        (0..CHANGE_COUNT)
            .map(|index| PathChange::moved_file(self.file(from, index), self.file(to, index)))
            .collect()
    }

    /// Index every generated file with the `prefix` name prefix.
    fn index_files(&self, prefix: &str) {
        let mut database = Database::open(&self.directory.path().join("filefind.redb")).expect("open database");
        let volume = IndexedVolume::new(
            "BENCH".into(),
            self.directory.path().to_string_lossy().into_owned(),
            VolumeType::Local,
        );
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        let entries: Vec<FileEntry> = (0..CHANGE_COUNT)
            .map(|index| {
                let path = self.file(prefix, index);
                FileEntry::new(volume_id, file_name(&path), path.to_string_lossy().into_owned(), false)
            })
            .collect();
        database.insert_files_batch(&entries).expect("insert files");
    }

    /// Index `count` files in another directory of the changed root, which no generated rename touches.
    fn index_other_files(&self, count: usize) {
        let mut database = Database::open(&self.directory.path().join("filefind.redb")).expect("open database");
        let volume = IndexedVolume::new(
            "BENCH".into(),
            self.directory.path().to_string_lossy().into_owned(),
            VolumeType::Local,
        );
        let volume_id = database.upsert_volume(&volume).expect("insert volume");
        let library = self.changed_root.join("Library");
        let entries: Vec<FileEntry> = (0..count)
            .map(|index| {
                let path = library
                    .join(format!("Show {}", index / 100))
                    .join(format!("Episode_{index}.mkv"));
                FileEntry::new(volume_id, file_name(&path), path.to_string_lossy().into_owned(), false)
            })
            .collect();
        database.insert_files_batch(&entries).expect("insert files");
    }
}

/// Benchmark renames of files that are not in the index.
fn bench_unindexed_renames(c: &mut Criterion) {
    let index = BenchIndex::new();
    let changes = index.renames("old", "new");

    let mut group = c.benchmark_group("index_updates/unindexed_renames");
    group.throughput(Throughput::Elements(CHANGE_COUNT as u64));
    group.bench_function("apply", |bencher| {
        bencher.iter(|| black_box(index.updater.apply(&changes)));
    });
    group.finish();
}

/// Benchmark renames of indexed files, renaming them back and forth.
fn bench_indexed_renames(c: &mut Criterion) {
    let index = BenchIndex::new();
    index.index_files("old");
    let forward = index.renames("old", "new");
    let backward = index.renames("new", "old");

    let mut group = c.benchmark_group("index_updates/indexed_renames");
    group.throughput(Throughput::Elements(2 * CHANGE_COUNT as u64));
    group.sample_size(20);
    group.bench_function("apply_forward_and_back", |bencher| {
        bencher.iter(|| {
            let moved_forward = index.updater.apply(&forward).moved;
            let moved_back = index.updater.apply(&backward).moved;
            assert_eq!(
                moved_forward + moved_back,
                2 * CHANGE_COUNT,
                "every rename should move an entry"
            );
            black_box(moved_forward + moved_back)
        });
    });
    group.finish();
}

/// Benchmark files that a copy created or overwrote, giving them another size each time.
fn bench_created_files(c: &mut Criterion) {
    let index = BenchIndex::new();
    index.index_files("other");
    let mut size = 0;

    let mut group = c.benchmark_group("index_updates/created_files");
    group.throughput(Throughput::Elements(CHANGE_COUNT as u64));
    group.sample_size(20);
    group.bench_function("apply", |bencher| {
        bencher.iter(|| {
            size += 1;
            let changes: Vec<PathChange> = (0..CHANGE_COUNT)
                .map(|file| PathChange::created_file(index.file("new", file), size, None))
                .collect();
            let added = index.updater.apply(&changes).added;
            assert_eq!(added, CHANGE_COUNT, "every file should be added");
            black_box(added)
        });
    });
    group.finish();
}

/// Benchmark renames that miss the index while it holds many other entries.
///
/// A miss is the common case, since the daemon applies most changes from the USN journal before the queue drains.
/// On Windows a miss also looks the path up without regard to letter case.
fn bench_missed_renames_in_large_index(c: &mut Criterion) {
    let index = BenchIndex::new();
    index.index_other_files(LARGE_INDEX_SIZE);
    let mut changes = index.renames("old", "new");
    changes.truncate(MISSED_CHANGE_COUNT);

    let mut group = c.benchmark_group("index_updates/missed_renames_in_large_index");
    group.throughput(Throughput::Elements(MISSED_CHANGE_COUNT as u64));
    group.sample_size(10);
    group.bench_function("apply", |bencher| {
        bencher.iter(|| black_box(index.updater.apply(&changes)));
    });
    group.finish();
}

/// File name of `path` as a string.
fn file_name(path: &Path) -> String {
    path.file_name()
        .expect("generated paths have a file name")
        .to_string_lossy()
        .into_owned()
}

criterion_group!(
    benches,
    bench_unindexed_renames,
    bench_indexed_renames,
    bench_created_files,
    bench_missed_renames_in_large_index
);
criterion_main!(benches);

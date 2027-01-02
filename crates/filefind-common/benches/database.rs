//! Criterion benchmarks for indexed file database operations.
//!
//! Uses deterministic redb fixtures, in memory or in a temporary directory, and never touches a live index.
//! The scan write benchmarks use a file-backed database like the daemon,
//! with entries in scrambled path order like an MFT read returns them.

use std::hint::black_box;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use filefind_common::database::{Database, DuplicateMatch, DuplicateOptions};
use filefind_common::memory_index::MemoryIndex;
use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
use tempfile::TempDir;

/// Number of entries written by each scan write benchmark, about one large drive of the user's setup.
const SCAN_WRITE_ENTRIES: usize = 100_000;

/// Multiplier that scrambles entry order, coprime with `SCAN_WRITE_ENTRIES`.
const SCRAMBLE_STEP: usize = 7_919;

/// Number of paths each exact path lookup benchmark looks up per iteration.
const LOOKUPS: usize = 1_000;

/// Create an in-memory benchmark database with a single indexed volume.
fn database_with_volume() -> (Database, i64) {
    let database = Database::open_in_memory().expect("open benchmark database");
    let volume = IndexedVolume {
        id: None,
        serial_number: "benchmark".into(),
        label: None,
        mount_point: "C:".into(),
        volume_type: VolumeType::Ntfs,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    };
    let volume_id = database.upsert_volume(&volume).expect("insert volume");
    (database, volume_id)
}

/// Generate `count` deterministic benchmark file entries with `duplicate_percent` duplicate stems.
fn entries(volume_id: i64, count: usize, duplicate_percent: usize) -> Vec<FileEntry> {
    (0..count)
        .map(|index| {
            let stem = if index % 100 < duplicate_percent {
                index / 2
            } else {
                index
            };
            let name = format!("project_{stem:08}.{}", if index % 4 == 0 { "jpg" } else { "txt" });
            FileEntry::new(
                volume_id,
                name.clone(),
                format!("C:\\folder_{:03}\\{index:08}_{name}", index % 100),
                false,
            )
        })
        .collect()
}

/// Build an in-memory database pre-populated with `count` entries.
fn fixture(count: usize, duplicate_percent: usize) -> Database {
    let (mut database, volume_id) = database_with_volume();
    database
        .insert_files_batch(&entries(volume_id, count, duplicate_percent))
        .expect("populate benchmark database");
    database
}

/// Return the benchmark entry counts to test, including 1M when `FILEFIND_BENCH_LARGE` is set.
fn sizes() -> Vec<usize> {
    let mut sizes = vec![10_000, 100_000];
    if std::env::var_os("FILEFIND_BENCH_LARGE").is_some() {
        sizes.push(1_000_000);
    }
    sizes
}

/// Benchmark batch inserting generated entries into an in-memory database.
fn bench_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("database/insert_batch");
    for count in [1_000, 10_000] {
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |bench, &count| {
            bench.iter_batched(
                || {
                    let (database, volume_id) = database_with_volume();
                    (database, entries(volume_id, count, 20))
                },
                |(mut database, files)| {
                    black_box(database.insert_files_batch(black_box(&files)).expect("insert files"));
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

/// Benchmark name, glob, and regex searches against `Database`.
fn bench_search(c: &mut Criterion) {
    let mut group = c.benchmark_group("database/search");
    for count in sizes() {
        let database = fixture(count, 20);
        group.bench_function(BenchmarkId::new("name_common", count), |bench| {
            bench.iter(|| {
                black_box(
                    database
                        .search_by_name(black_box("project_"), 100)
                        .expect("search names"),
                )
            });
        });
        group.bench_function(BenchmarkId::new("name_rare", count), |bench| {
            bench.iter(|| {
                black_box(
                    database
                        .search_by_name(black_box("project_00001234"), 100)
                        .expect("search names"),
                )
            });
        });
        group.bench_function(BenchmarkId::new("glob", count), |bench| {
            bench.iter(|| {
                black_box(
                    database
                        .search_by_glob(black_box("project_*.jpg"), 100)
                        .expect("search glob"),
                )
            });
        });
        group.bench_function(BenchmarkId::new("regex", count), |bench| {
            bench.iter(|| {
                black_box(
                    database
                        .search_by_regex(black_box(r"^project_\d{8}\.jpg$"), false, 100)
                        .expect("search regex"),
                )
            });
        });
    }
    group.finish();
}

/// Volume of the scan write benchmarks.
fn scan_volume() -> IndexedVolume {
    IndexedVolume {
        id: None,
        serial_number: "scan-benchmark".into(),
        label: None,
        mount_point: "D:".into(),
        volume_type: VolumeType::Ntfs,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    }
}

/// Entries of a scanned drive in the scrambled order an MFT read returns them.
fn scanned_entries(volume_id: i64) -> Vec<FileEntry> {
    (0..SCAN_WRITE_ENTRIES)
        .map(|position| {
            let index = position * SCRAMBLE_STEP % SCAN_WRITE_ENTRIES;
            let name = format!("file_{index:08}.mkv");
            let mut entry = FileEntry::new(
                volume_id,
                name.clone(),
                format!(r"D:\library_{:03}\season_{:02}\{name}", index % 500, index % 7),
                false,
            );
            entry.size = index as u64 * 1_024;
            entry.mft_reference = Some(index as u64 + 1_000);
            entry
        })
        .collect()
}

/// File-backed index holding one previous scan of the benchmark volume, with the volume id and the new scan.
fn previously_scanned_index() -> (TempDir, Database, i64, Vec<FileEntry>) {
    let directory = TempDir::new().expect("create benchmark directory");
    let mut database = Database::open(&directory.path().join("filefind.redb")).expect("open benchmark database");
    let volume_id = database.upsert_volume(&scan_volume()).expect("insert volume");
    let entries = scanned_entries(volume_id);
    database
        .insert_files_batch(&entries)
        .expect("populate benchmark database");
    (directory, database, volume_id, entries)
}

/// Benchmark clean and incremental 100k-entry scan writes to a file-backed database.
fn bench_scan_write(c: &mut Criterion) {
    let mut group = c.benchmark_group("database/scan_write");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(30));
    group.throughput(Throughput::Elements(SCAN_WRITE_ENTRIES as u64));
    group.bench_function(BenchmarkId::new("clean", SCAN_WRITE_ENTRIES), |bench| {
        bench.iter_batched(
            previously_scanned_index,
            |(_directory, mut database, volume_id, entries)| {
                database
                    .delete_files_for_volume(volume_id)
                    .expect("delete volume entries");
                black_box(database.insert_files_batch(&entries).expect("insert files"));
                database
            },
            BatchSize::PerIteration,
        );
    });
    group.bench_function(
        BenchmarkId::new("clean_rebuilding_indexes", SCAN_WRITE_ENTRIES),
        |bench| {
            bench.iter_batched(
                previously_scanned_index,
                |(_directory, mut database, volume_id, entries)| {
                    database.drop_secondary_file_indexes().expect("drop indexes");
                    database
                        .delete_files_for_volume(volume_id)
                        .expect("delete volume entries");
                    black_box(database.insert_files_batch(&entries).expect("insert files"));
                    database.create_secondary_file_indexes().expect("create indexes");
                    database
                },
                BatchSize::PerIteration,
            );
        },
    );
    group.bench_function(BenchmarkId::new("incremental", SCAN_WRITE_ENTRIES), |bench| {
        bench.iter_batched(
            previously_scanned_index,
            |(_directory, mut database, _volume_id, entries)| {
                black_box(database.insert_files_batch(&entries).expect("upsert files"));
                database
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// Benchmark duplicate stem grouping against `Database`.
fn bench_duplicates(c: &mut Criterion) {
    let mut group = c.benchmark_group("database/duplicates");
    for count in sizes() {
        for duplicate_percent in [2, 50] {
            let database = fixture(count, duplicate_percent);
            group.throughput(Throughput::Elements(count as u64));
            group.bench_function(
                BenchmarkId::new(format!("{duplicate_percent}_percent"), count),
                |bench| {
                    bench.iter(|| black_box(database.find_duplicates().expect("find duplicates")));
                },
            );
        }
    }
    group.finish();
}

/// Benchmark name, glob, and regex searches against [`MemoryIndex`].
fn bench_memory_search(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_index/search");
    for count in sizes() {
        let database = fixture(count, 20);
        let index = MemoryIndex::load_from_database(&database).expect("load memory index");
        group.bench_function(BenchmarkId::new("name_common", count), |bench| {
            bench.iter(|| black_box(index.search_by_name(black_box("project_"), 100)));
        });
        group.bench_function(BenchmarkId::new("name_rare", count), |bench| {
            bench.iter(|| black_box(index.search_by_name(black_box("project_00001234"), 100)));
        });
        group.bench_function(BenchmarkId::new("glob", count), |bench| {
            bench.iter(|| black_box(index.search_by_glob(black_box("project_*.jpg"), 100)));
        });
        group.bench_function(BenchmarkId::new("regex", count), |bench| {
            bench.iter(|| {
                black_box(
                    index
                        .search_by_regex(black_box(r"^project_\d{8}\.jpg$"), false, 100)
                        .expect("search regex"),
                )
            });
        });
    }
    group.finish();
}

/// Benchmark duplicate grouping by stem, normalized name, and size against [`MemoryIndex`].
fn bench_memory_duplicates(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_index/duplicates");
    for count in sizes() {
        for duplicate_percent in [2, 50] {
            let database = fixture(count, duplicate_percent);
            let index = MemoryIndex::load_from_database(&database).expect("load memory index");
            group.throughput(Throughput::Elements(count as u64));
            group.bench_function(
                BenchmarkId::new(format!("{duplicate_percent}_percent"), count),
                |bench| {
                    bench.iter(|| black_box(index.find_duplicates()));
                },
            );
            for (mode_name, match_mode) in [
                ("normalized", DuplicateMatch::Normalized),
                ("size", DuplicateMatch::Size),
            ] {
                let options = DuplicateOptions::new(match_mode);
                group.bench_function(
                    BenchmarkId::new(format!("{mode_name}_{duplicate_percent}_percent"), count),
                    |bench| {
                        bench.iter(|| black_box(index.find_duplicates_with_options(black_box(&options))));
                    },
                );
            }
        }
    }
    group.finish();
}

/// Benchmark rebuilding a full [`MemoryIndex`] snapshot from `filefind.redb`.
fn bench_memory_reload(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_index/reload");
    for count in sizes() {
        let database = fixture(count, 20);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new("load_from_database", count), |bench| {
            bench.iter(|| black_box(MemoryIndex::load_from_database(&database).expect("load memory index")));
        });
    }
    group.finish();
}

/// Benchmark subtree changes against [`MemoryIndex`], each restoring the index for the next iteration.
///
/// A daemon applies one of these for every directory a program deletes or renames,
/// so the cost per change matters more than the size of the subtree.
fn bench_memory_subtree(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_index/subtree");
    for count in sizes() {
        let database = fixture(count, 20);
        let mut index = MemoryIndex::load_from_database(&database).expect("load memory index");
        let single_file = index
            .search_by_path(r"C:\folder_042\", 1)
            .pop()
            .expect("fixture file in folder 042");
        group.bench_function(BenchmarkId::new("delete_one_entry_subtree", count), |bench| {
            bench.iter(|| {
                black_box(index.delete_files_under_path(black_box(&single_file.full_path)));
                index.upsert_file(&single_file);
            });
        });
        group.bench_function(BenchmarkId::new("delete_missing_subtree", count), |bench| {
            bench.iter(|| black_box(index.delete_files_under_path(black_box(r"C:\folder_042\missing"))));
        });
        group.bench_function(BenchmarkId::new("rebase_folder_forward_and_back", count), |bench| {
            bench.iter(|| {
                black_box(index.reconcile_moved_directory(r"C:\folder_042", r"C:\moved_042", "moved_042"));
                black_box(index.reconcile_moved_directory(r"C:\moved_042", r"C:\folder_042", "folder_042"));
            });
        });
    }
    group.finish();
}

/// Benchmark exact path lookups against [`MemoryIndex`].
fn bench_memory_lookup(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_index/lookup");
    for count in sizes() {
        let database = fixture(count, 20);
        let index = MemoryIndex::load_from_database(&database).expect("load memory index");
        let all_paths: Vec<String> = database
            .get_all_files()
            .expect("read fixture files")
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        let paths: Vec<&str> = (0..LOOKUPS)
            .filter_map(|position| all_paths.get(position * SCRAMBLE_STEP % all_paths.len()))
            .map(String::as_str)
            .collect();
        group.throughput(Throughput::Elements(LOOKUPS as u64));
        group.bench_function(BenchmarkId::new("contains_path", count), |bench| {
            bench.iter(|| paths.iter().filter(|path| index.contains_path(black_box(path))).count());
        });
        group.bench_function(BenchmarkId::new("get_file_by_path", count), |bench| {
            bench.iter(|| {
                paths
                    .iter()
                    .filter_map(|path| index.get_file_by_path(black_box(path)))
                    .count()
            });
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_insert,
    bench_search,
    bench_duplicates,
    bench_scan_write,
    bench_memory_search,
    bench_memory_duplicates,
    bench_memory_reload,
    bench_memory_subtree,
    bench_memory_lookup
);
criterion_main!(benches);

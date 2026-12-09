//! Benchmarks for acquiring cross-tool file locks.
//!
//! Compares locking a batch of files with one `try_acquire` call per file,
//! the way a tool locks a move batch file by file, against one `try_acquire_each` call for the whole batch.
//! Both hold every lock until the batch ends and then release them.

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use tempfile::TempDir;

use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};

/// Batch sizes measured, in files.
const BATCH_SIZES: [usize; 2] = [100, 300];

/// Lock groups of a move batch, each holding a source file and its destination.
fn move_groups(directory: &TempDir, count: usize) -> Vec<Vec<PathBuf>> {
    (0..count)
        .map(|index| {
            vec![
                directory.path().join(format!("source/file_{index}.mkv")),
                directory.path().join(format!("target/file_{index}.mkv")),
            ]
        })
        .collect()
}

/// Benchmark locking every group of a batch with separate calls and with one batch call.
fn bench_acquire_batch(c: &mut Criterion) {
    let directory = TempDir::new().expect("create temp directory");
    let store = ActiveLockStore::open_at(directory.path().join("cli-tools.redb"), "bench").expect("open lock store");

    let mut group = c.benchmark_group("locks/acquire_batch");
    group.sample_size(10);
    for count in BATCH_SIZES {
        let groups = move_groups(&directory, count);
        group.bench_with_input(
            BenchmarkId::new("one_call_per_file", count),
            &groups,
            |bencher, groups| {
                bencher.iter(|| {
                    let guards: Vec<_> = groups
                        .iter()
                        .filter_map(|paths| match store.try_acquire(paths, "move") {
                            Ok(AcquireOutcome::Acquired(guard)) => Some(guard),
                            _ => None,
                        })
                        .collect();
                    black_box(&guards);
                });
            },
        );
        group.bench_with_input(BenchmarkId::new("one_batch_call", count), &groups, |bencher, groups| {
            bencher.iter(|| {
                let batch = store.try_acquire_each(groups, "move").expect("acquire batch");
                black_box(batch.guard.locked_paths().len());
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_acquire_batch);
criterion_main!(benches);

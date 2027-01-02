//! Criterion benchmarks for the parallel directory walker.
//!
//! Walks generated temporary trees with the plain file system reader,
//! and with readers that add a delay per directory to model the round trips of a network share.
//! The staircase tree puts one slow directory at every depth,
//! which measures whether a slow directory holds back the directories deeper in the tree.
//! The file size group reads the size of every file of a walked tree on one thread and on the default thread count.

use std::fs;
use std::hint::black_box;
use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use cli_tools_common::test_support::TempTree;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use filefind_common::IndexScope;
use filefind_common::types::FileEntry;
use filefind_common::walk::{
    DEFAULT_METADATA_THREADS, DEFAULT_WALK_THREADS, DirectoryItem, DirectoryReader, FileMetadata, FileSystemReader,
    fill_file_metadata, walk_directory_with,
};

/// Delay of every directory read in the network models.
const NETWORK_ROUND_TRIP: Duration = Duration::from_millis(1);

/// Delay of a directory named "slow" in the staircase tree.
const SLOW_DIRECTORY_DELAY: Duration = Duration::from_millis(20);

/// Depth of the staircase tree.
const STAIRCASE_DEPTH: usize = 8;

/// Number of directories in the file size tree.
const SIZE_TREE_DIRECTORIES: usize = 100;

/// Number of files in each directory of the file size tree.
const SIZE_TREE_FILES_PER_DIRECTORY: usize = 100;

/// File system reader that waits before each directory read, longer for directories named "slow".
struct DelayedReader;

impl DirectoryReader for DelayedReader {
    fn read_directory(
        &self,
        directory: &Path,
        include: &(dyn Fn(&Path) -> bool + Sync),
    ) -> io::Result<Vec<io::Result<DirectoryItem>>> {
        let is_slow = directory.file_name().is_some_and(|name| name == "slow");
        thread::sleep(if is_slow {
            SLOW_DIRECTORY_DELAY
        } else {
            NETWORK_ROUND_TRIP
        });
        FileSystemReader.read_directory(directory, include)
    }
}

/// Tree of 40 directories with 5 subdirectories of 20 files each.
fn wide_tree() -> TempTree {
    let tree = TempTree::new();
    for directory in 0..40 {
        for subdirectory in 0..5 {
            for file in 0..20 {
                tree.file(&format!("dir{directory}/sub{subdirectory}/file{file}.txt"));
            }
        }
    }
    tree
}

/// Tree where every depth holds a slow leaf directory, a few files, and the directory that continues deeper.
fn staircase_tree() -> TempTree {
    let tree = TempTree::new();
    let mut prefix = String::new();
    for depth in 0..STAIRCASE_DEPTH {
        tree.file(&format!("{prefix}slow/file.txt"));
        for file in 0..5 {
            tree.file(&format!("{prefix}file{file}.txt"));
        }
        prefix = format!("{prefix}level{depth}/");
    }
    tree.file(&format!("{prefix}last.txt"));
    tree
}

/// Tree of 100 directories with 100 files each.
fn size_tree() -> TempTree {
    let tree = TempTree::new();
    for directory in 0..SIZE_TREE_DIRECTORIES {
        for file in 0..SIZE_TREE_FILES_PER_DIRECTORY {
            tree.file(&format!("dir{directory:03}/file{file:03}.txt"));
        }
    }
    tree
}

/// Size and times of the file at `path`, or the default when it cannot be read.
fn read_metadata(path: &str) -> FileMetadata {
    fs::metadata(path).map_or_else(
        |_| FileMetadata::default(),
        |metadata| FileMetadata {
            size: metadata.len(),
            created_time: metadata.created().ok(),
            modified_time: metadata.modified().ok(),
        },
    )
}

/// Scope that indexes only the root of `tree`.
fn scope_for(tree: &TempTree) -> IndexScope {
    IndexScope::new(vec![tree.path().to_string_lossy().into_owned()], Vec::new(), Vec::new())
}

/// Benchmark parallel directory walks on wide and staircase trees locally and with simulated latency.
fn bench_walk(c: &mut Criterion) {
    let mut group = c.benchmark_group("walk");
    group.sample_size(20);
    for (name, tree) in [("wide", wide_tree()), ("staircase", staircase_tree())] {
        let scope = scope_for(&tree);
        group.bench_function(BenchmarkId::new("local", name), |bench| {
            bench.iter(|| {
                black_box(
                    walk_directory_with(tree.path(), &scope, &FileSystemReader, DEFAULT_WALK_THREADS)
                        .expect("walk tree"),
                )
            });
        });
        group.bench_function(BenchmarkId::new("network", name), |bench| {
            bench.iter(|| {
                black_box(
                    walk_directory_with(tree.path(), &scope, &DelayedReader, DEFAULT_WALK_THREADS).expect("walk tree"),
                )
            });
        });
    }
    group.finish();
}

/// Benchmark reading the size and the times of every file of a walked tree on one thread
/// and on the default thread count.
///
/// This is the metadata pass of an MFT scan, whose enumeration returns only names.
fn bench_file_sizes(c: &mut Criterion) {
    let tree = size_tree();
    let scope = scope_for(&tree);
    let entries: Vec<FileEntry> = walk_directory_with(tree.path(), &scope, &FileSystemReader, DEFAULT_WALK_THREADS)
        .expect("walk tree")
        .into_iter()
        .map(|entry| entry.into_file_entry(0))
        .collect();
    let file_count = entries.iter().filter(|entry| !entry.is_directory).count();

    let mut group = c.benchmark_group("walk/file_sizes");
    group.sample_size(20);
    group.throughput(Throughput::Elements(file_count as u64));
    for threads in [1, DEFAULT_METADATA_THREADS] {
        group.bench_function(BenchmarkId::new("threads", threads), |bench| {
            bench.iter_batched_ref(
                || entries.clone(),
                |sized| fill_file_metadata(black_box(sized), threads, read_metadata).expect("read sizes"),
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench_walk, bench_file_sizes);
criterion_main!(benches);

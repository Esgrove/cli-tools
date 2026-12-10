//! Criterion benchmarks for the parallel directory walker.
//!
//! Walks generated temporary trees with the plain file system reader,
//! and with readers that add a delay per directory to model the round trips of a network share.
//! The staircase tree puts one slow directory at every depth,
//! which measures whether a slow directory holds back the directories deeper in the tree.

use std::hint::black_box;
use std::io;
use std::path::Path;
use std::thread;
use std::time::Duration;

use cli_tools_common::test_support::TempTree;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use filefind_common::IndexScope;
use filefind_common::walk::{
    DEFAULT_WALK_THREADS, DirectoryItem, DirectoryReader, FileSystemReader, walk_directory_with,
};

/// Delay of every directory read in the network models.
const NETWORK_ROUND_TRIP: Duration = Duration::from_millis(1);

/// Delay of a directory named "slow" in the staircase tree.
const SLOW_DIRECTORY_DELAY: Duration = Duration::from_millis(20);

/// Depth of the staircase tree.
const STAIRCASE_DEPTH: usize = 8;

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

criterion_group!(benches, bench_walk);
criterion_main!(benches);

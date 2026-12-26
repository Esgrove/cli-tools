//! Criterion benchmarks for `xtask clean` target discovery and parallel scanning.
//!
//! Measures recursive Rust and `CMake` project discovery over a multi-repository tree
//! and directory scanning across `Whole`, `Children`, and `Files` granularities.

use std::hint::black_box;
use std::time::SystemTime;

use cli_tools_common::test_support::TempTree;
use cli_tools_xtask::Platform;
use cli_tools_xtask::clean::{
    CleanGranularity, CleanOptions, CleanTarget, CleanTargetCategory, CleanTargetScope, CliCleanOverrides, PlatformEnv,
    UserCleanConfig, discover_targets_with_env, scan_targets,
};
use criterion::{Criterion, criterion_group, criterion_main};

/// Build a multi-repository workspace tree for discovery benchmarks.
fn discovery_tree() -> TempTree {
    let tree = TempTree::new();
    for index in 0..20 {
        let repo = format!("rust-repo-{index:02}");
        tree.file_with(&format!("{repo}/Cargo.toml"), "[workspace]\nmembers = []\n");
        tree.file_with(&format!("{repo}/src/lib.rs"), "pub fn item() {}\n");
        for shard in 0..5 {
            tree.file_with(&format!("{repo}/crates/crate-{shard}/Cargo.toml"), "[package]\n");
            tree.file_with(&format!("{repo}/crates/crate-{shard}/src/main.rs"), "fn main() {}\n");
        }
        for artifact in 0..20 {
            tree.file_with(&format!("{repo}/target/debug/deps/lib_{artifact}.rlib"), "rlib");
        }
        for object in 0..10 {
            tree.file_with(&format!("{repo}/.git/objects/aa/obj_{object}"), "git");
        }
        for pkg in 0..10 {
            tree.file_with(&format!("{repo}/node_modules/pkg-{pkg}/index.js"), "module");
        }
    }
    for index in 0..10 {
        let repo = format!("cpp-repo-{index:02}");
        tree.file_with(&format!("{repo}/CMakeLists.txt"), "project(demo)\n");
        tree.file_with(&format!("{repo}/src/main.cpp"), "int main() { return 0; }\n");
        tree.dir(&format!("{repo}/build/CMakeFiles"));
        tree.file_with(
            &format!("{repo}/build/CMakeCache.txt"),
            format!(
                "CMAKE_HOME_DIRECTORY:INTERNAL={}\n",
                tree.join(&repo).to_string_lossy().replace('\\', "/")
            ),
        );
        for object in 0..15 {
            tree.file_with(&format!("{repo}/build/obj/file_{object}.o"), "obj");
        }
    }
    tree.file_with("ignored-repo/Cargo.toml", "[package]\nname = 'ignored'\n");
    tree.file_with("ignored-repo/target/debug/ignored.bin", "skip");
    tree
}

/// Build a nested directory tree with `subdirs * files_per_subdir` files for scanning benchmarks.
fn scan_tree(subdirs: usize, files_per_subdir: usize) -> TempTree {
    let tree = TempTree::new();
    let payload = vec![b'x'; 256];
    for dir in 0..subdirs {
        for file in 0..files_per_subdir {
            tree.file_with(&format!("cache/dir_{dir:03}/file_{file:03}.bin"), &payload);
        }
    }
    tree
}

/// Construct a single [`CleanTarget`] pointing at `tree.join("cache")`.
fn cache_target(tree: &TempTree, granularity: CleanGranularity) -> CleanTarget {
    CleanTarget {
        id: "bench-cache".to_owned(),
        alias: None,
        label: "Bench cache".to_owned(),
        category: CleanTargetCategory::Custom,
        scope: CleanTargetScope::Project,
        path: tree.join("cache"),
        project_root: Some(tree.path().to_path_buf()),
        granularity,
        days: 0,
        keep_empty_dir: false,
    }
}

/// Benchmark `discover_targets_with_env` on a multi-repository tree with skip rules.
fn bench_clean_discover(c: &mut Criterion) {
    let tree = discovery_tree();
    let cli = CliCleanOverrides {
        project_only: true,
        skip: vec![tree.join("ignored-repo")],
        ..CliCleanOverrides::default()
    };
    let options = CleanOptions::resolve(
        &cli,
        None,
        &UserCleanConfig::default(),
        Some(tree.path()),
        Platform::MacOs,
        false,
    )
    .expect("resolve benchmark clean options");
    let env = PlatformEnv::default();

    let mut group = c.benchmark_group("clean_discover");
    group.sample_size(30);
    group.bench_function("multi_repo_tree", |bench| {
        bench.iter(|| {
            black_box(
                discover_targets_with_env(&options, tree.path(), Platform::MacOs, &env)
                    .expect("discover benchmark targets"),
            )
        });
    });
    group.finish();
}

/// Benchmark `scan_targets` across `Whole`, `Children`, and `Files` granularities.
fn bench_clean_scan(c: &mut Criterion) {
    let options = CleanOptions::resolve(
        &CliCleanOverrides::default(),
        None,
        &UserCleanConfig::default(),
        None,
        Platform::MacOs,
        false,
    )
    .expect("resolve benchmark scan options");
    let now = SystemTime::now();

    let whole_tree = scan_tree(50, 80);
    let children_tree = scan_tree(30, 60);
    let files_tree = scan_tree(64, 50);

    let whole_target = cache_target(&whole_tree, CleanGranularity::Whole);
    let children_target = cache_target(&children_tree, CleanGranularity::Children);
    let files_target = cache_target(&files_tree, CleanGranularity::Files);

    let mut group = c.benchmark_group("clean_scan");
    group.sample_size(20);
    group.bench_function("whole_4000_files", |bench| {
        bench.iter(|| black_box(scan_targets(vec![whole_target.clone()], Vec::new(), &options, now)));
    });
    group.bench_function("children_1800_files", |bench| {
        bench.iter(|| black_box(scan_targets(vec![children_target.clone()], Vec::new(), &options, now)));
    });
    group.bench_function("files_3200_files", |bench| {
        bench.iter(|| black_box(scan_targets(vec![files_target.clone()], Vec::new(), &options, now)));
    });
    group.finish();
}

criterion_group!(benches, bench_clean_discover, bench_clean_scan);
criterion_main!(benches);

//! Criterion benchmarks for the shared index scope rules.
//!
//! Runs `IndexScope::is_excluded` and `IndexScope::is_included` over generated Windows
//! and Unix paths with a realistic set of roots, directory exclusions, and filename globs.

use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use filefind_common::IndexScope;

const PATH_COUNT: usize = 10_000;

const DIRECTORY_NAMES: &[&str] = &[
    "Documents",
    "Projects",
    "node_modules",
    "Cache",
    "Photos",
    "Temp",
    "Backups",
    "src",
    "build",
    "Ääkköset",
];

const FILE_NAMES: &[&str] = &[
    "report.pdf",
    "draft.tmp",
    "~$notes.docx",
    "Thumbs.db",
    "main.rs",
    "holiday.jpg",
    "object.o",
    "movie.2024.mkv",
];

/// Build a representative Windows [`IndexScope`] with roots, exclusions, and globs.
fn windows_scope() -> IndexScope {
    IndexScope::new(
        vec![
            r"C:\Users\me".to_string(),
            r"D:\Media\".to_string(),
            r"\\nas\share".to_string(),
        ],
        vec![
            "node_modules".to_string(),
            r"*\Cache".to_string(),
            "c:/users/me/temp*".to_string(),
            "*backup*".to_string(),
            r"C:\Users\me\AppData".to_string(),
        ],
        vec![
            "*.tmp".to_string(),
            "~$*".to_string(),
            "Thumbs.db".to_string(),
            r"*\build\*.o".to_string(),
        ],
    )
}

/// Build a representative Unix [`IndexScope`] with roots, exclusions, and globs.
fn unix_scope() -> IndexScope {
    IndexScope::new(
        vec!["/Users/me".to_string(), "/Volumes/Media/".to_string()],
        vec![
            "node_modules".to_string(),
            "*/Cache".to_string(),
            "/users/me/temp*".to_string(),
            "*backup*".to_string(),
        ],
        vec![
            "*.tmp".to_string(),
            "~$*".to_string(),
            "Thumbs.db".to_string(),
            "*/build/*.o".to_string(),
        ],
    )
}

/// Pick an item by `index`, wrapping around the end of `items`.
fn pick<'a>(items: &[&'a str], index: usize) -> &'a str {
    items.get(index % items.len()).copied().unwrap_or_default()
}

/// Build `count` deterministic paths under the given roots, joined with `separator`.
fn generated_paths(roots: &[&str], separator: char, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| {
            let root = pick(roots, index);
            let depth = 1 + index % 5;
            let mut path = String::from(root);
            for level in 0..depth {
                path.push(separator);
                path.push_str(pick(DIRECTORY_NAMES, index / (level + 1) + level));
            }
            path.push(separator);
            path.push_str(pick(FILE_NAMES, index));
            path
        })
        .collect()
}

/// Benchmark root ownership and exclusion checks across generated Windows and Unix paths.
fn bench_scope(criterion: &mut Criterion) {
    let windows_paths = generated_paths(
        &[
            r"C:\Users\me",
            r"c:\users\ME",
            r"D:\Media",
            r"\\nas\share",
            r"E:\Other",
            "C:/Users/me",
        ],
        '\\',
        PATH_COUNT,
    );
    let unix_paths = generated_paths(&["/Users/me", "/Volumes/Media", "/opt/other"], '/', PATH_COUNT);
    let cases = [
        ("windows", windows_scope(), windows_paths),
        ("unix", unix_scope(), unix_paths),
    ];

    let mut group = criterion.benchmark_group("scope");
    group.throughput(Throughput::Elements(PATH_COUNT as u64));
    for (label, scope, paths) in &cases {
        group.bench_function(format!("is_included_{label}"), |bencher| {
            bencher.iter(|| {
                paths
                    .iter()
                    .filter(|path| scope.is_included(black_box(path), None))
                    .count()
            });
        });
        group.bench_function(format!("is_excluded_{label}"), |bencher| {
            bencher.iter(|| {
                paths
                    .iter()
                    .filter(|path| scope.is_excluded(black_box(path), None))
                    .count()
            });
        });
        group.bench_function(format!("most_specific_root_{label}"), |bencher| {
            bencher.iter(|| {
                paths
                    .iter()
                    .filter(|path| scope.most_specific_root(black_box(path)).is_some())
                    .count()
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_scope);
criterion_main!(benches);

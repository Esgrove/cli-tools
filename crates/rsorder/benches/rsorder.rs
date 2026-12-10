//! Benchmarks for the `rsorder` check and fix.
//!
//! Measures checking every Rust source of this repository, which is what the pre-commit hook and the xtask run do,
//! and fixing a generated file whose items are all in reverse order.

use std::hint::black_box;
use std::path::Path;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

use cli_tools_rsorder::{WarningOptions, check_source, check_source_with_warnings, fix_source};

/// Read every Rust source of the repository outside build output and test fixtures.
fn repository_sources() -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    walkdir::WalkDir::new(&root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(name.as_ref(), "target" | "fixtures" | ".git")
        })
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file() && entry.path().extension().is_some_and(|extension| extension == "rs")
        })
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .filter(|text| check_source(text).is_ok())
        .collect()
}

/// Build a file of 200 functions and structs whose ranks are in reverse order.
fn reversed_source() -> String {
    (0..50)
        .map(|index| {
            format!(
                "\n/// Helper {index}.\nfn helper_{index}() {{\n    let value = {index};\n}}\n\
                 \n/// Entry {index}.\npub fn entry_{index}() -> usize {{\n    {index}\n}}\n\
                 \n/// State {index}.\nenum State{index} {{\n    Idle,\n}}\n\
                 \n/// Limit {index}.\nconst LIMIT_{index}: usize = {index};\n"
            )
        })
        .fold(String::from("//! Generated module.\n"), |mut source, block| {
            source.push_str(&block);
            source
        })
}

/// Benchmark checking all Rust sources in this repository for order violations and guideline warnings.
fn bench_repository(criterion: &mut Criterion) {
    let sources = repository_sources();
    let bytes: usize = sources.iter().map(String::len).sum();
    let options = WarningOptions::default();
    let mut group = criterion.benchmark_group("repository");
    group.sample_size(20);
    group.throughput(Throughput::Bytes(bytes as u64));
    group.bench_function("check", |bencher| {
        bencher.iter(|| {
            for source in black_box(&sources) {
                black_box(check_source(source).ok());
            }
        });
    });
    group.bench_function("check_with_warnings", |bencher| {
        bencher.iter(|| {
            for source in black_box(&sources) {
                black_box(check_source_with_warnings(source, &options).ok());
            }
        });
    });
    group.finish();
}

/// Benchmark fixing a generated file whose items are all in reverse order.
fn bench_fix(criterion: &mut Criterion) {
    let source = reversed_source();
    let mut group = criterion.benchmark_group("fix");
    group.throughput(Throughput::Bytes(source.len() as u64));
    group.bench_function("reversed_200_items", |bencher| {
        bencher.iter(|| black_box(fix_source(black_box(&source)).ok()));
    });
    group.finish();
}

criterion_group!(benches, bench_repository, bench_fix);
criterion_main!(benches);

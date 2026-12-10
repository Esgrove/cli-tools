//! Criterion benchmarks for `filefind-web` analytics, directory rollups, and generation caching.

use std::hint::black_box;
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use criterion::{Criterion, criterion_group, criterion_main};
use filefind_common::{
    DirectoryListQuery, EntryKindFilter, FileEntry, IndexedVolume, MemoryIndex, VolumeType, WebSearchFilter,
    WebSortDirection, WebSortField,
};
use filefind_web::{InProcessSource, WebDataSource};

/// Build a synthetic `MemoryIndex` with `file_count` files distributed across nested directories.
fn build_synthetic_index(file_count: usize) -> MemoryIndex {
    let mut index = MemoryIndex::new();
    let volume = IndexedVolume {
        id: Some(1),
        serial_number: "BENCH".to_string(),
        label: Some("Data".to_string()),
        mount_point: "D:\\".to_string(),
        volume_type: VolumeType::Ntfs,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    };
    index.set_volumes(vec![volume]);

    let extensions = ["mkv", "mp4", "jpg", "png", "pdf", "rs", "toml", "zip", "flac", "txt"];
    let mut entries = Vec::with_capacity(file_count + 500);
    for dir_idx in 0..500usize {
        let top = dir_idx / 25;
        let path = format!("D:\\Root{top:02}\\Folder{dir_idx:03}");
        entries.push(FileEntry::new(1, format!("Folder{dir_idx:03}"), path, true));
    }
    for file_idx in 0..file_count {
        let dir_idx = file_idx % 500;
        let top = dir_idx / 25;
        let ext = extensions.get(file_idx % extensions.len()).copied().unwrap_or("bin");
        let name = format!("item_{file_idx:06}.{ext}");
        let full_path = format!("D:\\Root{top:02}\\Folder{dir_idx:03}\\{name}");
        let size = ((file_idx as u64 % 500) + 1) * 4096;
        let mut entry = FileEntry::new(1, name, full_path, false);
        entry.size = size;
        entry.modified_time = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + (file_idx as u64 * 17)));
        entries.push(entry);
    }

    index.upsert_files(&entries);
    index
}

/// Benchmark cold and cached analytics, directory rollups, and filtered web search on 25k entries.
fn bench_analytics_and_rollup(criterion: &mut Criterion) {
    let index = build_synthetic_index(25_000);
    let shared = Arc::new(RwLock::new(index));
    let source = WebDataSource::InProcess(InProcessSource::from_memory_index(shared.clone(), None, None));

    let mut group = criterion.benchmark_group("filefind_web_analytics");

    group.bench_function("cold_analytics_25k", |bencher| {
        bencher.iter(|| {
            let guard = shared.read().expect("read lock");
            let rollup = guard.compute_directory_rollup(None);
            let analytics = guard.compute_analytics_with_rollup(None, 1_750_000_000, &rollup);
            drop(guard);
            black_box(analytics);
        });
    });

    group.bench_function("cold_rollup_25k", |bencher| {
        bencher.iter(|| {
            let guard = shared.read().expect("read lock");
            let rollup = guard.compute_directory_rollup(None);
            drop(guard);
            black_box(rollup);
        });
    });

    let precomputed_rollup = shared.read().expect("read lock").compute_directory_rollup(None);
    group.bench_function("cold_analytics_only_25k", |bencher| {
        bencher.iter(|| {
            let guard = shared.read().expect("read lock");
            let analytics = guard.compute_analytics_with_rollup(None, 1_750_000_000, &precomputed_rollup);
            drop(guard);
            black_box(analytics);
        });
    });

    group.bench_function("find_duplicates_25k", |bencher| {
        bencher.iter(|| {
            let guard = shared.read().expect("read lock");
            let duplicates = guard.find_duplicates();
            drop(guard);
            black_box(duplicates);
        });
    });

    let web_filter = WebSearchFilter {
        kind: EntryKindFilter::Files,
        path_prefix: Some("D:\\Root00\\".to_string()),
        extensions: vec!["mkv".to_string(), "mp4".to_string(), "rs".to_string()],
        sort_by: WebSortField::Extension,
        sort_dir: WebSortDirection::Asc,
        ..WebSearchFilter::default()
    };
    group.bench_function("search_filtered_ext_25k", |bencher| {
        bencher.iter(|| {
            let guard = shared.read().expect("read lock");
            let page = guard.search_filtered(black_box(&web_filter)).expect("filtered search");
            drop(guard);
            black_box(page);
        });
    });

    // Prime the generation cache before benchmarking warm lookups.
    let _ = source.analytics(None);

    group.bench_function("cached_analytics_25k", |bencher| {
        bencher.iter(|| {
            let analytics = source.analytics(None).expect("cached analytics");
            black_box(analytics);
        });
    });

    group.bench_function("cached_explorer_root_25k", |bencher| {
        bencher.iter(|| {
            let listing = source
                .list_directory(&DirectoryListQuery {
                    path: Some("D:\\".to_string()),
                    volume_id: Some(1),
                    sort_by: WebSortField::Size,
                    sort_dir: WebSortDirection::Desc,
                    limit: 100,
                })
                .expect("explorer listing");
            black_box(listing);
        });
    });

    group.bench_function("cached_explorer_subfolder_25k", |bencher| {
        bencher.iter(|| {
            let listing = source
                .list_directory(&DirectoryListQuery {
                    path: Some("D:\\Root00\\Folder000".to_string()),
                    volume_id: Some(1),
                    sort_by: WebSortField::Name,
                    sort_dir: WebSortDirection::Asc,
                    limit: 100,
                })
                .expect("subfolder listing");
            black_box(listing);
        });
    });

    group.finish();
}

criterion_group!(benches, bench_analytics_and_rollup);
criterion_main!(benches);

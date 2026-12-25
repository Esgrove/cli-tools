//! Benchmarks of copying one large file and a tree of many small files on the drive of the temporary directory.
//!
//! The large file does not fit the caches of a drive, so its numbers show the transfer rate.
//! The small files show the cost of opening, creating, and closing each file.
//! Set `TMP` on Windows or `TMPDIR` elsewhere to measure another drive.

use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use criterion::{Criterion, SamplingMode, Throughput, criterion_group, criterion_main};

use cli_tools_common::OverwritePolicy;
use cli_tools_common::file_handling::{
    CopyOptions, PipelineOptions, copy_dir_recursive, copy_file_with_times, stage_file_copy_pipelined,
};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{COPY_FILE_NO_BUFFERING, COPYFILE2_EXTENDED_PARAMETERS, CopyFile2};

/// Size of the generated large file.
const LARGE_FILE_SIZE: usize = 1024 * 1024 * 1024;

/// Size of the blocks the large file is written in.
const BLOCK_SIZE: usize = 8 * 1024 * 1024;

/// Number of generated small files.
const SMALL_FILE_COUNT: usize = 5000;

/// Number of small files in each directory of the tree.
const SMALL_FILES_PER_DIRECTORY: usize = 100;

/// Size of each small file.
const SMALL_FILE_SIZE: usize = 16 * 1024;

/// Warm-up time of each group, which one copy already exceeds.
const WARM_UP_TIME: Duration = Duration::from_millis(500);

/// Write the large file with content that does not compress to nothing.
fn create_large_file(path: &Path) -> io::Result<()> {
    let mut state = 0x9E37_79B9_u32;
    let block: Vec<u8> = (0..BLOCK_SIZE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect();
    let mut file = fs::File::create(path)?;
    for _ in 0..LARGE_FILE_SIZE / BLOCK_SIZE {
        file.write_all(&block)?;
    }
    file.sync_all()
}

/// Write the small files into numbered directories below `root`.
fn create_small_files(root: &Path) -> io::Result<()> {
    let content = vec![0x5A_u8; SMALL_FILE_SIZE];
    for index in 0..SMALL_FILE_COUNT {
        let directory = root.join(format!("directory-{:03}", index / SMALL_FILES_PER_DIRECTORY));
        fs::create_dir_all(&directory)?;
        fs::write(directory.join(format!("file-{index:05}.bin")), &content)?;
    }
    Ok(())
}

/// Time `iterations` copies to `target`, removing the target after each one outside the measured time.
fn time_copies(iterations: u64, target: &Path, copy: impl Fn(&Path)) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iterations {
        let start = Instant::now();
        copy(target);
        elapsed += start.elapsed();
        if target.is_dir() {
            fs::remove_dir_all(target).expect("remove target");
        } else {
            fs::remove_file(target).expect("remove target");
        }
    }
    elapsed
}

/// Measure copying one large file.
fn bench_large_file(criterion: &mut Criterion) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let source = directory.path().join("large.bin");
    create_large_file(&source).expect("large file");
    let target = directory.path().join("target");

    let mut group = criterion.benchmark_group("copy_large_file");
    group.sample_size(10);
    group.warm_up_time(WARM_UP_TIME);
    group.sampling_mode(SamplingMode::Flat);
    group.measurement_time(Duration::from_secs(8));
    group.throughput(Throughput::Bytes(LARGE_FILE_SIZE as u64));
    group.bench_function("buffered", |bencher| {
        bencher.iter_custom(|iterations| {
            time_copies(iterations, &target, |target| {
                black_box(copy_file_with_times(&source, target).expect("copy"));
            })
        });
    });
    group.bench_function("pipelined", |bencher| {
        bencher.iter_custom(|iterations| {
            time_copies(iterations, &target, |target| {
                copy_pipelined(&source, target);
            })
        });
    });
    #[cfg(windows)]
    for (name, flags) in [("copyfile2", 0), ("copyfile2_unbuffered", COPY_FILE_NO_BUFFERING)] {
        group.bench_function(name, |bencher| {
            bencher.iter_custom(|iterations| {
                time_copies(iterations, &target, |target| {
                    copy_with_system_call(&source, target, flags);
                })
            });
        });
    }
    group.finish();
}

/// Copy one file through the reader and writer pipeline.
fn copy_pipelined(source: &Path, target: &Path) {
    stage_file_copy_pipelined(
        source,
        target,
        CopyOptions::new(OverwritePolicy::Error),
        PipelineOptions::default(),
        &mut |chunk| {
            black_box(chunk);
        },
        &|_| true,
    )
    .expect("copy")
    .publish(OverwritePolicy::Error)
    .expect("publish");
}

/// Copy one file with `CopyFile2`, the copy function of Windows.
#[cfg(windows)]
#[expect(unsafe_code, reason = "the comparison calls the Win32 copy function")]
fn copy_with_system_call(source: &Path, target: &Path, flags: u32) {
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let parameters = COPYFILE2_EXTENDED_PARAMETERS {
        dwSize: u32::try_from(size_of::<COPYFILE2_EXTENDED_PARAMETERS>()).expect("structure size"),
        dwCopyFlags: flags,
        ..Default::default()
    };
    let (source, target) = (wide(source), wide(target));
    // SAFETY: Both paths are null terminated and outlive the call, and the parameters carry their own size.
    let result = unsafe { CopyFile2(source.as_ptr(), target.as_ptr(), &raw const parameters) };
    assert!(result >= 0, "CopyFile2 failed with {result:#x}");
}

/// Measure copying a tree of small files.
fn bench_small_files(criterion: &mut Criterion) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let source = directory.path().join("source");
    create_small_files(&source).expect("small files");
    let target = directory.path().join("target");

    let mut group = criterion.benchmark_group("copy_small_files");
    group.sample_size(10);
    group.warm_up_time(WARM_UP_TIME);
    group.sampling_mode(SamplingMode::Flat);
    group.measurement_time(Duration::from_secs(10));
    group.throughput(Throughput::Elements(SMALL_FILE_COUNT as u64));
    group.bench_function("sequential", |bencher| {
        bencher.iter_custom(|iterations| {
            time_copies(iterations, &target, |target| {
                copy_dir_recursive(&source, target).expect("copy");
            })
        });
    });
    group.finish();
}

criterion_group!(benches, bench_large_file, bench_small_files);
criterion_main!(benches);

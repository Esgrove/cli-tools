//! Benchmarks of whole jobs on the drive of the temporary directory.
//!
//! The small files show what the worker threads gain,
//! on the local drive and with a delay for each copy that models a network share.
//! The large files show what verification costs, and what the overlap of verifying and copying saves.
//! Set `TMP` on Windows or `TMPDIR` elsewhere to measure another drive.

use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use cli_tools_common::file_handling::{ChunkObserver, CopyOptions, CopyProgress, StagedCopy};
use cli_tools_common::{OverwritePolicy, RegularFileIdentity, RenameOutcome};
use cli_tools_db::locks::ActiveLockStore;
use criterion::{Criterion, SamplingMode, Throughput, criterion_group, criterion_main};

use cli_tools_filemove::{
    JobControl, JobEnvironment, JobLocks, JobProgress, JobState, Operation, RunSettings, SkipConflicts, SystemBackend,
    TransferBackend, TransferJob, TransferOptions, VerifyMode, run_job,
};

/// Number of generated small files.
const SMALL_FILE_COUNT: usize = 5000;

/// Number of small files copied with a delay, which would take minutes with all of them.
const DELAYED_FILE_COUNT: usize = 500;

/// Size of each small file.
const SMALL_FILE_SIZE: usize = 16 * 1024;

/// Number of small files in each directory.
const FILES_PER_DIRECTORY: usize = 100;

/// Number of generated large files.
const LARGE_FILE_COUNT: usize = 4;

/// Size of each large file.
const LARGE_FILE_SIZE: usize = 256 * 1024 * 1024;

/// Time a network share takes to open, create, and close a file.
const SHARE_DELAY: Duration = Duration::from_millis(5);

/// The real file operations with a delay before each copy.
struct DelayedBackend {
    /// The delay.
    delay: Duration,
}

impl TransferBackend for DelayedBackend {
    fn rename(&self, source: &Path, target: &Path, policy: OverwritePolicy) -> io::Result<RenameOutcome> {
        SystemBackend::default().rename(source, target, policy)
    }

    fn stage(
        &self,
        source: &Path,
        target: &Path,
        options: CopyOptions,
        observe: Option<ChunkObserver<'_>>,
        progress: CopyProgress<'_>,
    ) -> io::Result<StagedCopy> {
        thread::sleep(self.delay);
        SystemBackend::default().stage(source, target, options, observe, progress)
    }

    fn read_back(&self, path: &Path, observe: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<u64> {
        SystemBackend::default().read_back(path, observe)
    }

    fn remove_source(&self, source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()> {
        SystemBackend::default().remove_source(source, identity)
    }
}

/// Write files into numbered directories below `root`, and return `root`.
fn create_files(root: PathBuf, count: usize, size: usize) -> PathBuf {
    let content: Vec<u8> = (0..size).map(|index| (index * 31 % 251) as u8).collect();
    for index in 0..count {
        let directory = root.join(format!("directory-{:03}", index / FILES_PER_DIRECTORY));
        fs::create_dir_all(&directory).expect("directory");
        fs::write(directory.join(format!("file-{index:05}.bin")), &content).expect("file");
    }
    root
}

/// Time `iterations` copies of a directory, removing the copy after each one outside the measured time.
fn time_jobs(
    iterations: u64,
    source: &Path,
    backend: &dyn TransferBackend,
    settings: &RunSettings,
    verify: VerifyMode,
) -> Duration {
    let target = source.with_extension("target");
    let database = source.with_extension("redb");
    let locks = JobLocks::new(Some(
        ActiveLockStore::open_at(database, "bench").expect("lock database"),
    ));
    let options = TransferOptions {
        verify,
        ..TransferOptions::default()
    };
    let job = TransferJob::new(Operation::Copy, [source.to_path_buf()], &target, options).expect("job");
    let mut elapsed = Duration::ZERO;
    for _ in 0..iterations {
        let start = Instant::now();
        let summary = run_job(
            &job,
            JobEnvironment {
                control: &JobControl::new(options),
                progress: &JobProgress::default(),
                observer: &(),
                resolver: &SkipConflicts,
                backend,
                locks: &locks,
                recorder: None,
                settings,
                earlier: None,
            },
        );
        elapsed += start.elapsed();
        assert_eq!((summary.state, summary.problems.len()), (JobState::Finished, 0));
        fs::remove_dir_all(&target).expect("remove target");
    }
    elapsed
}

/// Measure copying many small files with different thread counts.
fn bench_small_files(criterion: &mut Criterion) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let local = create_files(directory.path().join("local"), SMALL_FILE_COUNT, SMALL_FILE_SIZE);
    let share = create_files(directory.path().join("share"), DELAYED_FILE_COUNT, SMALL_FILE_SIZE);
    let delayed = DelayedBackend { delay: SHARE_DELAY };
    let cases: [(&str, &Path, &dyn TransferBackend, usize); 2] = [
        ("copy_small_files", &local, &SystemBackend::default(), SMALL_FILE_COUNT),
        ("copy_small_files_to_share", &share, &delayed, DELAYED_FILE_COUNT),
    ];
    for (name, source, backend, count) in cases {
        let mut group = criterion.benchmark_group(name);
        group.sample_size(10);
        group.warm_up_time(Duration::from_millis(100));
        group.sampling_mode(SamplingMode::Flat);
        group.measurement_time(Duration::from_secs(5));
        group.throughput(Throughput::Elements(count as u64));
        for threads in [1, 4, 8, 16] {
            let settings = RunSettings {
                threads: NonZeroUsize::new(threads).expect("not zero"),
                ..RunSettings::default()
            };
            group.bench_function(format!("{threads}_threads"), |bencher| {
                bencher.iter_custom(|iterations| time_jobs(iterations, source, backend, &settings, VerifyMode::Size));
            });
        }
        group.finish();
    }
}

/// Measure copying large files with and without hashing them.
fn bench_large_files(criterion: &mut Criterion) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let source = create_files(directory.path().join("large"), LARGE_FILE_COUNT, LARGE_FILE_SIZE);
    let mut group = criterion.benchmark_group("copy_large_files");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.sampling_mode(SamplingMode::Flat);
    group.measurement_time(Duration::from_secs(10));
    group.throughput(Throughput::Bytes((LARGE_FILE_COUNT * LARGE_FILE_SIZE) as u64));
    for (name, verify, overlap_verification) in [
        ("not_verified", VerifyMode::None, true),
        ("hashed", VerifyMode::Hash, true),
        ("hashed_without_overlap", VerifyMode::Hash, false),
    ] {
        let settings = RunSettings {
            overlap_verification,
            ..RunSettings::default()
        };
        group.bench_function(name, |bencher| {
            bencher
                .iter_custom(|iterations| time_jobs(iterations, &source, &SystemBackend::default(), &settings, verify));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_small_files, bench_large_files);
criterion_main!(benches);

//! Shared BLAKE3 hashing and file fingerprint helpers.
//!
//! Fingerprints use file size and modification time to identify unchanged files.
//! Hash helpers verify that a file's fingerprint remains stable while its contents are read.

use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::Context;

/// Size of chunks used when hashing files with progress reporting.
const HASH_BUFFER_SIZE: usize = 4 * 1024 * 1024;

/// File metadata used to determine whether cached analysis is still valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    /// File size in bytes.
    pub size_bytes: u64,
    /// Modification time as nanoseconds since the Unix epoch.
    pub modified_time_ns: i64,
}

/// Read the metadata fingerprint for a file.
///
/// # Errors
/// Returns an error when file metadata or its modification time cannot be read.
pub fn fingerprint_file(path: &Path) -> anyhow::Result<FileFingerprint> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("Failed to read metadata for {}", path.display()))?;
    let modified = metadata
        .modified()
        .with_context(|| format!("Failed to read modification time for {}", path.display()))?;
    let modified_time_ns = system_time_to_unix_nanos(modified);

    Ok(FileFingerprint {
        size_bytes: metadata.len(),
        modified_time_ns,
    })
}

/// Calculate the BLAKE3 hash for a file.
///
/// # Errors
/// Returns an error when the file cannot be read.
pub fn hash_file(path: &Path) -> anyhow::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher
        .update_mmap_rayon(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(hasher.finalize())
}

/// Calculate the BLAKE3 hash for a file using sequential buffered reads.
///
/// The callback receives the number of bytes read after each chunk.
/// Sequential reads avoid issuing many simultaneous random reads against network drives.
///
/// # Errors
/// Returns an error when the file cannot be opened or read.
pub fn hash_file_with_progress(path: &Path, report_progress: impl FnMut(u64)) -> anyhow::Result<blake3::Hash> {
    let file = std::fs::File::open(path).with_context(|| format!("Failed to read {}", path.display()))?;
    hash_reader_with_progress(file, path, report_progress)
}

/// Calculate a BLAKE3 hash and reject it if the file changed while being read.
///
/// # Errors
/// Returns an error when the file cannot be read or its fingerprint changes during hashing.
pub fn hash_file_if_unchanged(path: &Path, expected: FileFingerprint) -> anyhow::Result<blake3::Hash> {
    let hash = hash_file(path)?;
    verify_file_unchanged(path, expected)?;
    Ok(hash)
}

/// Calculate a buffered BLAKE3 hash with progress reporting and reject changed files.
///
/// # Errors
/// Returns an error when the file cannot be read or its fingerprint changes during hashing.
pub fn hash_file_if_unchanged_with_progress(
    path: &Path,
    expected: FileFingerprint,
    report_progress: impl FnMut(u64),
) -> anyhow::Result<blake3::Hash> {
    let hash = hash_file_with_progress(path, report_progress)?;
    verify_file_unchanged(path, expected)?;
    Ok(hash)
}

/// Calculate the BLAKE3 hash from a [`Read`] stream using sequential buffered reads.
fn hash_reader_with_progress(
    mut reader: impl Read,
    path: &Path,
    mut report_progress: impl FnMut(u64),
) -> anyhow::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; HASH_BUFFER_SIZE];

    loop {
        let bytes_read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(bytes_read) => bytes_read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).with_context(|| format!("Failed to read {}", path.display())),
        };
        let Some(chunk) = buffer.get(..bytes_read) else {
            anyhow::bail!("Read more bytes than the buffer capacity from {}", path.display());
        };
        hasher.update(chunk);
        report_progress(bytes_read as u64);
    }

    Ok(hasher.finalize())
}

/// Convert a [`std::time::SystemTime`] to signed nanoseconds relative to the Unix epoch.
///
/// Pre-1970 timestamps map to negative nanoseconds instead of collapsing to zero.
fn system_time_to_unix_nanos(time: std::time::SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
        Err(error) => {
            let before_epoch = error.duration().as_nanos();
            i64::try_from(before_epoch).map_or(i64::MIN, |nanos| -nanos)
        }
    }
}

/// Verify that a file still has the expected fingerprint.
fn verify_file_unchanged(path: &Path, expected: FileFingerprint) -> anyhow::Result<()> {
    let current = fingerprint_file(path)?;
    if current != expected {
        anyhow::bail!("{} changed while it was being hashed", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod test_file_hash {
    use super::*;

    #[test]
    fn fingerprints_and_hashes_file_contents() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("sample.bin");
        std::fs::write(&path, b"sample contents").expect("should write sample file");

        let fingerprint = fingerprint_file(&path).expect("should fingerprint file");
        let hash = hash_file_if_unchanged(&path, fingerprint).expect("should hash unchanged file");

        assert_eq!(fingerprint.size_bytes, 15);
        assert_eq!(hash, blake3::hash(b"sample contents"));
    }

    #[test]
    fn rejects_stale_expected_fingerprint() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("sample.bin");
        std::fs::write(&path, b"sample contents").expect("should write sample file");
        let mut stale_fingerprint = fingerprint_file(&path).expect("should fingerprint file");
        stale_fingerprint.size_bytes += 1;

        let result = hash_file_if_unchanged(&path, stale_fingerprint);

        assert!(result.is_err());
    }

    #[test]
    fn different_contents_have_different_hashes() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.bin");
        let second_path = temp_directory.path().join("second.bin");
        std::fs::write(&first_path, b"first").expect("should write first file");
        std::fs::write(&second_path, b"other").expect("should write second file");

        assert_ne!(
            hash_file(&first_path).expect("should hash first file"),
            hash_file(&second_path).expect("should hash second file")
        );
    }

    #[test]
    fn empty_file_has_expected_hash() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("empty.bin");
        std::fs::write(&path, []).expect("should create empty file");

        assert_eq!(hash_file(&path).expect("should hash empty file"), blake3::hash(b""));
    }

    #[test]
    fn identical_contents_at_different_paths_have_same_hash() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let first_path = temp_directory.path().join("first.bin");
        let second_path = temp_directory.path().join("second.bin");
        std::fs::write(&first_path, b"identical").expect("should write first file");
        std::fs::write(&second_path, b"identical").expect("should write second file");

        assert_eq!(
            hash_file(&first_path).expect("should hash first file"),
            hash_file(&second_path).expect("should hash second file")
        );
    }

    #[test]
    fn missing_file_errors_include_path_context() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("missing.bin");

        let fingerprint_error = fingerprint_file(&path).expect_err("missing file should not have a fingerprint");
        let hash_error = hash_file(&path).expect_err("missing file should not have a hash");

        assert!(fingerprint_error.to_string().contains("Failed to read metadata"));
        assert!(fingerprint_error.to_string().contains("missing.bin"));
        assert!(hash_error.to_string().contains("Failed to read"));
        assert!(hash_error.to_string().contains("missing.bin"));
    }

    #[test]
    fn buffered_hash_reports_every_read_byte() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("sample.bin");
        let contents = vec![42; HASH_BUFFER_SIZE + 17];
        std::fs::write(&path, &contents).expect("should write sample file");
        let mut reported_bytes = 0;

        let hash = hash_file_with_progress(&path, |bytes_read| reported_bytes += bytes_read)
            .expect("should hash file with progress");

        assert_eq!(reported_bytes, contents.len() as u64);
        assert_eq!(hash, blake3::hash(&contents));
    }

    #[test]
    fn buffered_hash_rejects_stale_expected_fingerprint() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let path = temp_directory.path().join("sample.bin");
        std::fs::write(&path, b"sample contents").expect("should write sample file");
        let mut stale_fingerprint = fingerprint_file(&path).expect("should fingerprint file");
        stale_fingerprint.size_bytes += 1;

        let result = hash_file_if_unchanged_with_progress(&path, stale_fingerprint, |_| {});

        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_file_hash_interrupted {
    use std::io;

    use super::*;

    struct IntermittentInterruptedReader<'a> {
        data: &'a [u8],
        offset: usize,
        interrupt_next: bool,
    }

    impl Read for IntermittentInterruptedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.offset >= self.data.len() {
                return Ok(0);
            }
            if self.interrupt_next {
                self.interrupt_next = false;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            self.interrupt_next = true;
            let remaining = &self.data[self.offset..];
            let count = remaining.len().min(buf.len()).min(7);
            buf[..count].copy_from_slice(&remaining[..count]);
            self.offset += count;
            Ok(count)
        }
    }

    #[test]
    fn retries_interrupted_reads_and_reports_exact_progress() {
        let payload = b"interrupted stream contents across multiple small chunks";
        let reader = IntermittentInterruptedReader {
            data: payload,
            offset: 0,
            interrupt_next: true,
        };
        let mut reported_bytes = 0u64;

        let hash = hash_reader_with_progress(reader, Path::new("interrupted.bin"), |n| {
            reported_bytes += n;
        })
        .expect("interrupted reads should be retried");

        assert_eq!(reported_bytes, payload.len() as u64);
        assert_eq!(hash, blake3::hash(payload));
    }

    #[test]
    fn hash_reader_propagates_non_interrupted_errors_and_converts_epoch_times() {
        struct BrokenReader;
        impl Read for BrokenReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken"))
            }
        }

        assert!(hash_reader_with_progress(BrokenReader, Path::new("broken.bin"), |_| {}).is_err());

        let after_epoch = std::time::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(5);
        assert_eq!(system_time_to_unix_nanos(after_epoch), 10_000_000_000);
        assert_eq!(system_time_to_unix_nanos(before_epoch), -5_000_000_000);
    }
}

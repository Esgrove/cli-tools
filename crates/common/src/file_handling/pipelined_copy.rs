//! Copying one large file with a reader thread and a writer that overlap.
//!
//! [`stage_file_copy_pipelined`] reads the source on its own thread into a small pool of large buffers
//! while the calling thread writes them, so reading and writing two drives happen at the same time.
//! Every chunk is shown to a callback on the reader thread, so a caller can hash the source without reading it twice.
//!
//! On Windows the files are opened without buffering,
//! so a large copy does not push everything else out of the file cache,
//! and the target gets its final size before the first write.
//! Unbuffered handles transfer whole sectors between aligned addresses, which [`AlignedBuffer`] provides.
//! A file system that refuses unbuffered handles gets ordinary ones.
//!
//! [`read_file_unbuffered`] reads a file back past the cache, to verify what the device stored.

use std::fs;
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_SEQUENTIAL_SCAN};

use super::progress_copy::stopped_error;
use super::staged_copy::{CopyFiles, stage_copy_with};
use super::{CopyOptions, CopyProgress, RegularFileIdentity, StagedCopy};

/// Alignment of the buffers and of the transfer sizes, which covers drives with 512 byte and 4 KiB sectors.
const SECTOR_ALIGNMENT: usize = 4096;

/// Default size of one buffer.
const DEFAULT_BUFFER_SIZE: usize = 8 * 1024 * 1024;

/// Default number of buffers, which lets the reader stay ahead of the writer without queuing much.
const DEFAULT_BUFFER_COUNT: usize = 4;

/// Callback that sees every chunk of the source in order, on the reader thread.
pub type ChunkObserver<'a> = &'a mut (dyn FnMut(&[u8]) + Send);

/// Sizes of the buffer pool of one pipelined copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineOptions {
    /// Size of one buffer in bytes, rounded up to whole sectors.
    pub buffer_size: usize,
    /// Number of buffers that move between the reader and the writer, at least one.
    pub buffer_count: usize,
}

/// A buffer whose usable part starts at a sector aligned address.
struct AlignedBuffer {
    /// The allocation, which is larger than the usable part by the alignment.
    storage: Vec<u8>,
    /// Start of the usable part.
    start: usize,
    /// Size of the usable part, a multiple of the alignment.
    size: usize,
}

/// A buffer that the reader filled.
struct FilledBuffer {
    /// The buffer.
    buffer: AlignedBuffer,
    /// Number of bytes read into it.
    length: usize,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        Self {
            buffer_size: DEFAULT_BUFFER_SIZE,
            buffer_count: DEFAULT_BUFFER_COUNT,
        }
    }
}

impl AlignedBuffer {
    /// Allocate a buffer of at least `size` bytes, rounded up to whole sectors.
    fn new(size: usize) -> Self {
        let size = size.max(1).next_multiple_of(SECTOR_ALIGNMENT);
        let storage = vec![0_u8; size + SECTOR_ALIGNMENT];
        let start = storage.as_ptr().align_offset(SECTOR_ALIGNMENT);
        Self { storage, start, size }
    }

    /// The first `length` bytes.
    fn filled(&self, length: usize) -> io::Result<&[u8]> {
        self.storage
            .get(self.start..self.start + length.min(self.size))
            .ok_or_else(|| io::Error::other("The copy buffer is not aligned"))
    }

    /// The whole usable part.
    fn as_mut_slice(&mut self) -> io::Result<&mut [u8]> {
        self.storage
            .get_mut(self.start..self.start + self.size)
            .ok_or_else(|| io::Error::other("The copy buffer is not aligned"))
    }
}

/// Copy one file to a temporary sibling of `target` like [`super::stage_file_copy`], with overlapping reads and writes.
///
/// `observe` sees every chunk of the source in order on the reader thread.
/// `progress` receives the size of every written chunk on the calling thread, and stops the copy by returning false.
///
/// # Errors
/// Returns `InvalidInput` if the source is not a file, is the target of a copy that is not part of a move,
/// or changed while it was copied, [`io::ErrorKind::Interrupted`] if `progress` stopped the copy,
/// or any I/O error from copying.
pub fn stage_file_copy_pipelined(
    source: &Path,
    target: &Path,
    options: CopyOptions,
    pipeline: PipelineOptions,
    observe: ChunkObserver<'_>,
    progress: CopyProgress<'_>,
) -> io::Result<StagedCopy> {
    stage_copy_with(source, target, options, |files| {
        copy_bytes(&files, pipeline, observe, progress)
    })
}

/// Read a file from start to end past the file cache, and return its size.
///
/// `observe` sees every chunk in order, and stops the read by returning false.
/// On other platforms than Windows the file is read through the cache.
///
/// # Errors
/// Returns [`io::ErrorKind::Interrupted`] if `observe` stopped the read, or any I/O error from reading.
pub fn read_file_unbuffered(
    path: &Path,
    buffer_size: usize,
    mut observe: impl FnMut(&[u8]) -> bool,
) -> io::Result<u64> {
    let file = open_for_reading(path)?;
    let size = file.metadata()?.len();
    let mut buffer = AlignedBuffer::new(buffer_size);
    let mut offset = 0;
    while offset < size {
        let length = fill_buffer(&file, &mut buffer, size - offset)?;
        if !observe(buffer.filled(length)?) {
            return Err(stopped_error());
        }
        offset += length as u64;
    }
    Ok(offset)
}

/// Move the bytes of the source to the temporary file through the reader thread, and return their number.
fn copy_bytes(
    files: &CopyFiles<'_>,
    pipeline: PipelineOptions,
    observe: ChunkObserver<'_>,
    progress: CopyProgress<'_>,
) -> io::Result<u64> {
    let size = files.source_size;
    if size == 0 {
        return Ok(0);
    }
    // The first handle holds the identity, and the file could have been replaced before this one opened.
    let reader = open_for_reading(files.source_path)?;
    if RegularFileIdentity::from_open_file(&reader)? != files.source_identity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Source file changed while copying: {}", files.source_path.display()),
        ));
    }
    let writer = open_for_writing(files.target_path)?;
    // Allocating everything up front avoids fragments, and a full drive fails here instead of near the end.
    writer.set_len(size)?;

    let buffer_count = pipeline.buffer_count.max(1);
    let (filled_sender, filled_receiver) = sync_channel(buffer_count);
    let (empty_sender, empty_receiver) = sync_channel(buffer_count);
    for _ in 0..buffer_count {
        // The channel holds every buffer, so this never blocks and the receiver is still here.
        let _ = empty_sender.send(AlignedBuffer::new(pipeline.buffer_size));
    }

    let written = std::thread::scope(|scope| {
        let reading = scope.spawn(move || read_chunks(&reader, size, &empty_receiver, &filled_sender, observe));
        let written = write_chunks(&writer, filled_receiver, &empty_sender, progress);
        // A failed writer has dropped its receiver, so the reader stops at its next chunk.
        drop(empty_sender);
        let read = reading
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("The reader thread of the copy panicked")));
        // Both ends can fail when one of them stops, and the writer's error is the reason then.
        written.and_then(|written| read.map(|()| written))
    })?;
    // The last write covered a whole sector, so the padding is cut off again.
    writer.set_len(size)?;
    if written != size {
        return Err(io::Error::other(format!("Copied {written} of {size} bytes")));
    }
    Ok(size)
}

/// Read the source into empty buffers and pass them on, until its end or until the writer is gone.
fn read_chunks(
    reader: &fs::File,
    size: u64,
    empty: &Receiver<AlignedBuffer>,
    filled: &SyncSender<FilledBuffer>,
    observe: ChunkObserver<'_>,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < size {
        let Ok(mut buffer) = empty.recv() else {
            break;
        };
        let length = fill_buffer(reader, &mut buffer, size - offset)?;
        observe(buffer.filled(length)?);
        if filled.send(FilledBuffer { buffer, length }).is_err() {
            break;
        }
        offset += length as u64;
    }
    Ok(())
}

/// Write filled buffers in order and hand them back, and return the number of source bytes written.
#[expect(
    clippy::needless_pass_by_value,
    reason = "dropping the receiver on return is what stops the reader"
)]
fn write_chunks(
    mut writer: &fs::File,
    filled: Receiver<FilledBuffer>,
    empty: &SyncSender<AlignedBuffer>,
    progress: CopyProgress<'_>,
) -> io::Result<u64> {
    let mut written = 0;
    for FilledBuffer { buffer, length } in &filled {
        // Unbuffered handles only write whole sectors. The bytes after the end are cut off when the copy is done.
        writer.write_all(buffer.filled(length.next_multiple_of(SECTOR_ALIGNMENT))?)?;
        written += length as u64;
        // The reader is gone after its last chunk, and does not need the buffer then.
        let _ = empty.send(buffer);
        if !progress(length as u64) {
            return Err(stopped_error());
        }
    }
    Ok(written)
}

/// Fill the buffer from the current position of `reader`, up to the `remaining` bytes of the file.
///
/// # Errors
/// Returns `UnexpectedEof` when the file ends early, or any I/O error from reading.
fn fill_buffer(mut reader: &fs::File, buffer: &mut AlignedBuffer, remaining: u64) -> io::Result<usize> {
    let slice = buffer.as_mut_slice()?;
    let expected = usize::try_from(remaining).unwrap_or(usize::MAX).min(slice.len());
    let mut length = 0;
    while length < expected {
        // The request always covers the rest of the buffer, since unbuffered reads ask for whole sectors.
        let rest = slice.get_mut(length..).unwrap_or_default();
        match reader.read(rest) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "The file became shorter while it was read",
                ));
            }
            Ok(count) => length += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    // A file that grew returns more than expected, and the identity check after the copy rejects it.
    Ok(length.min(expected))
}

/// Open a file for sequential reading without buffering where the file system supports it.
fn open_for_reading(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    if let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)
    {
        return Ok(file);
    }
    fs::File::open(path)
}

/// Open an existing file for writing without buffering where the file system supports it.
fn open_for_writing(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    if let Ok(file) = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_NO_BUFFERING)
        .open(path)
    {
        return Ok(file);
    }
    fs::OpenOptions::new().write(true).open(path)
}

#[cfg(test)]
mod test_pipelined_copy {
    use std::cell::Cell;

    use super::*;
    use crate::OverwritePolicy;
    use crate::test_support::TempTree;

    /// Two sectors, so a few kilobytes already cross the boundaries of the buffers.
    const SMALL_PIPELINE: PipelineOptions = PipelineOptions {
        buffer_size: 2 * SECTOR_ALIGNMENT,
        buffer_count: 2,
    };

    const OPTIONS: CopyOptions = CopyOptions::new(OverwritePolicy::Error);

    /// Content without a repeating block, so a chunk in the wrong place shows.
    fn numbered_bytes(size: usize) -> Vec<u8> {
        (0..size)
            .map(|index| (index % 251) as u8 ^ (index / 4096) as u8)
            .collect()
    }

    /// Copy `content` through the pipeline, and check the copy, the observed chunks, and the reported progress.
    fn check_copy(content: &[u8], pipeline: PipelineOptions) {
        let tree = TempTree::new();
        let source = tree.file_with("source.bin", content);
        let mut observed = Vec::new();
        let reported = Cell::new(0);

        let staged = stage_file_copy_pipelined(
            &source,
            &tree.join("target.bin"),
            OPTIONS.with_flush(true),
            pipeline,
            &mut |chunk| observed.extend_from_slice(chunk),
            &|bytes| {
                reported.set(reported.get() + bytes);
                true
            },
        )
        .unwrap();
        assert_eq!(staged.bytes(), content.len() as u64);
        staged.publish(OverwritePolicy::Error).unwrap();

        assert!(
            fs::read(tree.join("target.bin")).unwrap() == content,
            "{}",
            content.len()
        );
        assert!(observed == content, "{}", content.len());
        assert_eq!(reported.get(), content.len() as u64);
        assert_eq!(tree.files(), ["source.bin", "target.bin"]);
    }

    #[test]
    fn copies_sizes_around_the_sector_and_buffer_boundaries() {
        let buffer = SMALL_PIPELINE.buffer_size;
        for size in [
            0,
            1,
            511,
            512,
            513,
            SECTOR_ALIGNMENT - 1,
            SECTOR_ALIGNMENT,
            SECTOR_ALIGNMENT + 1,
            buffer - 1,
            buffer,
            buffer + 1,
            3 * buffer - 1,
            3 * buffer,
            3 * buffer + 1,
            10 * buffer + 77,
        ] {
            check_copy(&numbered_bytes(size), SMALL_PIPELINE);
        }
    }

    #[test]
    fn copies_with_the_default_and_with_degenerate_buffers() {
        let content = numbered_bytes(DEFAULT_BUFFER_SIZE + 5);
        check_copy(&content, PipelineOptions::default());
        let single = PipelineOptions {
            buffer_size: 0,
            buffer_count: 0,
        };
        check_copy(&numbered_bytes(3 * SECTOR_ALIGNMENT + 9), single);
    }

    #[test]
    fn a_stop_between_chunks_leaves_nothing_behind() {
        for chunks_before_stop in [1, 3] {
            let tree = TempTree::new();
            let source = tree.file_with("source.bin", numbered_bytes(40 * SECTOR_ALIGNMENT));
            let chunks = Cell::new(0);

            let error = stage_file_copy_pipelined(
                &source,
                &tree.join("target.bin"),
                OPTIONS,
                SMALL_PIPELINE,
                &mut |_| {},
                &|_| {
                    chunks.set(chunks.get() + 1);
                    chunks.get() < chunks_before_stop
                },
            )
            .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(chunks.get(), chunks_before_stop);
            assert_eq!(tree.files(), ["source.bin"]);
        }
    }

    #[test]
    fn a_missing_source_or_target_directory_is_an_error() {
        let tree = TempTree::with_entries(&["source.bin"]);
        for (source, target) in [("missing.bin", "target.bin"), ("source.bin", "missing/target.bin")] {
            let result = stage_file_copy_pipelined(
                &tree.join(source),
                &tree.join(target),
                OPTIONS,
                SMALL_PIPELINE,
                &mut |_| {},
                &|_| true,
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        assert_eq!(tree.files(), ["source.bin"]);
    }

    /// FAT and exFAT have other sector sizes and no stable file IDs.
    /// Runs only when `CLI_TOOLS_TEST_FAT_VOLUME` names the root of such a volume.
    #[test]
    fn copies_on_a_fat_volume() {
        let Some(volume) = std::env::var_os("CLI_TOOLS_TEST_FAT_VOLUME") else {
            return;
        };
        let directory = tempfile::Builder::new()
            .prefix("cli-tools-pipelined-copy-")
            .tempdir_in(volume)
            .unwrap();
        let source = directory.path().join("source.bin");
        let target = directory.path().join("target.bin");
        for size in [1, SECTOR_ALIGNMENT, 5 * SECTOR_ALIGNMENT + 3] {
            let content = numbered_bytes(size);
            fs::write(&source, &content).unwrap();
            stage_file_copy_pipelined(&source, &target, OPTIONS, SMALL_PIPELINE, &mut |_| {}, &|_| true)
                .unwrap()
                .publish(OverwritePolicy::Overwrite)
                .unwrap();
            assert!(fs::read(&target).unwrap() == content, "{size}");
        }
    }
}

#[cfg(test)]
mod test_read_file_unbuffered {
    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn reads_every_byte_in_order() {
        let tree = TempTree::new();
        for size in [
            0,
            1,
            SECTOR_ALIGNMENT,
            2 * SECTOR_ALIGNMENT + 1,
            9 * SECTOR_ALIGNMENT - 1,
        ] {
            let content: Vec<u8> = (0..size).map(|index| (index % 253) as u8).collect();
            let path = tree.file_with("file.bin", &content);
            let mut read = Vec::new();

            let count = read_file_unbuffered(&path, 2 * SECTOR_ALIGNMENT, |chunk| {
                read.extend_from_slice(chunk);
                true
            })
            .unwrap();

            assert_eq!(count, size as u64);
            assert!(read == content, "{size}");
        }
    }

    #[test]
    fn stops_when_the_callback_returns_false() {
        let tree = TempTree::new();
        let path = tree.file_with("file.bin", vec![1; 10 * SECTOR_ALIGNMENT]);
        let mut calls = 0;

        let error = read_file_unbuffered(&path, SECTOR_ALIGNMENT, |_| {
            calls += 1;
            calls < 3
        })
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls, 3);
    }
}

#[cfg(test)]
mod test_pipelined_copy_properties {
    use proptest::prelude::*;

    use super::*;
    use crate::OverwritePolicy;
    use crate::test_support::TempTree;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Any size and buffer pool copies every byte, and the observer sees the same bytes.
        #[test]
        fn property_copies_every_byte(
            content in proptest::collection::vec(any::<u8>(), 0..60_000),
            buffer_size in 1_usize..20_000,
            buffer_count in 1_usize..5,
        ) {
            let tree = TempTree::new();
            let source = tree.file_with("source.bin", &content);
            let mut observed = Vec::new();
            stage_file_copy_pipelined(
                &source,
                &tree.join("target.bin"),
                CopyOptions::new(OverwritePolicy::Error),
                PipelineOptions { buffer_size, buffer_count },
                &mut |chunk| observed.extend_from_slice(chunk),
                &|_| true,
            )
            .unwrap()
            .publish(OverwritePolicy::Error)
            .unwrap();
            prop_assert!(fs::read(tree.join("target.bin")).unwrap() == content);
            prop_assert!(observed == content);
        }
    }
}

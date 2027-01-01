//! Copying one file through a staged temporary sibling that the caller publishes.
//!
//! [`stage_file_copy`] writes the copy next to its target and returns a [`StagedCopy`],
//! so a caller can verify the copy before [`StagedCopy::publish`] renames it into place.
//! A staged copy that is never published removes its temporary file,
//! so a failed, stopped, or crashed copy never leaves a partial file under the final name.
//! [`copy_file_with_progress`] stages and publishes in one call.

use std::fs;
use std::io;
#[cfg(windows)]
use std::os::windows::fs::FileTimesExt;
use std::path::{Path, PathBuf};

use super::copy::create_unique_sibling_file;
#[cfg(windows)]
use super::windows_metadata::{copy_attributes, copy_streams};
use super::{
    CopyProgress, OverwritePolicy, RegularFileIdentity, RenameOutcome, dispose_verified_regular_file_with,
    paths_refer_to_same_file, progress_copy, remove_file_or_symlink, remove_staging_path, safe_rename,
};

/// Extension of the temporary sibling that holds a copy until it is published.
pub const STAGED_COPY_EXTENSION: &str = "copy-tmp";

/// How one file is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOptions {
    /// What to do when the target already exists and is a different file.
    pub policy: OverwritePolicy,
    /// Flush the copy to the device before it can be published,
    /// which a caller needs before reading it back to verify what the device stored.
    pub flush: bool,
    /// Copy the alternate data streams on Windows, where the target file system has them.
    pub streams: bool,
    /// The copy is part of a move, so the source is removed once the copy is published.
    ///
    /// The target may be a link to the source then, since publishing the copy replaces that link.
    pub is_move: bool,
}

/// A finished copy in a temporary sibling of its target, waiting to be published.
///
/// Dropping it without publishing removes the temporary file.
#[derive(Debug)]
#[must_use = "a staged copy is removed when it is dropped without being published"]
pub struct StagedCopy {
    /// The temporary file, which is `None` once it was published.
    temporary_path: Option<PathBuf>,
    /// The final path of the copy.
    target: PathBuf,
    /// Number of copied bytes.
    bytes: u64,
    /// Identity of the source that was copied, or `None` for a symbolic link.
    source_identity: Option<RegularFileIdentity>,
}

/// Open files of one copy that are handed to the code moving the bytes.
pub(super) struct CopyFiles<'a> {
    /// The source, open for reading at its start.
    pub(super) source: &'a fs::File,
    /// The empty temporary file, open for writing.
    pub(super) target: &'a fs::File,
    /// Path of the source.
    #[cfg_attr(
        not(feature = "transfer"),
        expect(dead_code, reason = "only the pipeline reopens the files")
    )]
    pub(super) source_path: &'a Path,
    /// Path of the temporary file.
    #[cfg_attr(
        not(feature = "transfer"),
        expect(dead_code, reason = "only the pipeline reopens the files")
    )]
    pub(super) target_path: &'a Path,
    /// Identity of the source before the copy.
    #[cfg_attr(
        not(feature = "transfer"),
        expect(dead_code, reason = "only the pipeline reopens the files")
    )]
    pub(super) source_identity: RegularFileIdentity,
    /// Size of the source before the copy.
    #[cfg_attr(
        not(feature = "transfer"),
        expect(dead_code, reason = "only the pipeline reopens the files")
    )]
    pub(super) source_size: u64,
}

/// Reader that shows every chunk it reads to a callback.
struct ObservedReader<'a, R> {
    /// The reader that the bytes come from.
    reader: R,
    /// Callback that sees the bytes of every read in order.
    observe: &'a mut dyn FnMut(&[u8]),
}

/// Result of copying or publishing one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// The target holds the complete copy of this many bytes.
    Copied(u64),
    /// The target is a different existing file and the policy was [`OverwritePolicy::Skip`].
    SkippedExisting,
}

impl CopyOptions {
    /// Create options with the given policy that keep all metadata and leave flushing to the operating system.
    #[must_use]
    pub const fn new(policy: OverwritePolicy) -> Self {
        Self {
            policy,
            flush: false,
            streams: true,
            is_move: false,
        }
    }

    /// Set whether the copy is flushed to the device before it can be published.
    #[must_use]
    pub const fn with_flush(mut self, flush: bool) -> Self {
        self.flush = flush;
        self
    }

    /// Set whether the alternate data streams are copied on Windows.
    #[must_use]
    pub const fn with_streams(mut self, streams: bool) -> Self {
        self.streams = streams;
        self
    }

    /// Set whether the copy is part of a move, which may replace a link to the source.
    #[must_use]
    pub const fn with_move(mut self, is_move: bool) -> Self {
        self.is_move = is_move;
        self
    }
}

impl StagedCopy {
    /// Path of the temporary file that holds the copy.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.temporary_path.as_deref().unwrap_or(&self.target)
    }

    /// Number of copied bytes.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Identity of the source that was copied, or `None` when a symbolic link was copied.
    ///
    /// [`remove_copied_source`] takes it, so a source that changed after the copy is never removed.
    #[must_use]
    pub const fn source_identity(&self) -> Option<RegularFileIdentity> {
        self.source_identity
    }

    /// Rename the copy to its target, respecting `policy` for a target that appeared in the meantime.
    ///
    /// # Errors
    /// Returns an error if the rename fails, or the target exists and the policy refuses to replace it.
    /// The temporary file is removed then.
    pub fn publish(mut self, policy: OverwritePolicy) -> io::Result<CopyOutcome> {
        self.try_publish(policy)
    }

    /// Rename the copy to its target like [`Self::publish`], and keep the copy when that fails.
    ///
    /// A new file is often open in another program for a moment, such as a virus scanner,
    /// so a caller can wait and call this again instead of copying the file once more.
    ///
    /// # Errors
    /// Returns an error if the rename fails, or the target exists and the policy refuses to replace it.
    pub fn try_publish(&mut self, policy: OverwritePolicy) -> io::Result<CopyOutcome> {
        let Some(temporary_path) = &self.temporary_path else {
            return Ok(CopyOutcome::Copied(self.bytes));
        };
        match safe_rename(temporary_path, &self.target, policy)? {
            RenameOutcome::SkippedExisting => Ok(CopyOutcome::SkippedExisting),
            RenameOutcome::Renamed | RenameOutcome::CaseRenamed | RenameOutcome::Unchanged => {
                self.temporary_path = None;
                Ok(CopyOutcome::Copied(self.bytes))
            }
        }
    }

    /// Remove a copy that was not published, and return the path of its temporary file when that stays behind.
    #[must_use]
    pub fn discard(mut self) -> Option<PathBuf> {
        let temporary_path = self.temporary_path.take()?;
        remove_staging_path(&temporary_path);
        fs::symlink_metadata(&temporary_path).is_ok().then_some(temporary_path)
    }
}

impl Drop for StagedCopy {
    fn drop(&mut self) {
        if let Some(temporary_path) = &self.temporary_path {
            remove_staging_path(temporary_path);
        }
    }
}

impl<R: io::Read> io::Read for ObservedReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        (self.observe)(buffer.get(..count).unwrap_or_default());
        Ok(count)
    }
}

/// Copy one file, keeping its modification time and permissions, and report the copied bytes to `progress`.
///
/// On Windows the copy also keeps the creation time, the hidden, system, and archive attributes,
/// and the alternate data streams.
/// The copy goes to a temporary sibling and is renamed into place once it is complete.
/// When `progress` returns false the copy stops, nothing is left behind,
/// and the call fails with [`io::ErrorKind::Interrupted`].
///
/// # Errors
/// Returns `InvalidInput` if the source and target are the same file,
/// `AlreadyExists` if the target exists and the policy is [`OverwritePolicy::Error`],
/// `IsADirectory` if the policy is [`OverwritePolicy::Overwrite`] and the target is a directory,
/// or any I/O error from copying.
pub fn copy_file_with_progress(
    source: &Path,
    target: &Path,
    options: CopyOptions,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<CopyOutcome> {
    if target_is_skipped(source, target, options.policy)? {
        return Ok(CopyOutcome::SkippedExisting);
    }
    stage_file_copy(source, target, options, progress)?.publish(options.policy)
}

/// Copy one file to a temporary sibling of `target` without touching the target itself.
///
/// A symbolic link is recreated as a link on Unix.
/// On Windows the file it points to is copied, since creating links needs extra privileges there.
///
/// # Errors
/// Returns `InvalidInput` if the source is not a file, is the target of a copy that is not part of a move,
/// or changed while it was copied, [`io::ErrorKind::Interrupted`] if `progress` stopped the copy,
/// or any I/O error from copying.
pub fn stage_file_copy(
    source: &Path,
    target: &Path,
    options: CopyOptions,
    progress: Option<CopyProgress<'_>>,
) -> io::Result<StagedCopy> {
    stage_copy_with(source, target, options, |files| write_contents(&files, progress))
}

/// Copy one file to a temporary sibling of `target` like [`stage_file_copy`], and show its bytes to `observe`.
///
/// `observe` sees every chunk of the source in order, so a caller can hash the source without reading it twice.
///
/// # Errors
/// Returns the errors of [`stage_file_copy`].
pub fn stage_file_copy_observed(
    source: &Path,
    target: &Path,
    options: CopyOptions,
    observe: &mut dyn FnMut(&[u8]),
    progress: CopyProgress<'_>,
) -> io::Result<StagedCopy> {
    stage_copy_with(source, target, options, |files| {
        let mut reader = ObservedReader {
            reader: files.source,
            observe,
        };
        progress_copy::copy_with_progress(&mut reader, &mut { files.target }, progress)
    })
}

/// Remove the source of a move once its copy is published.
///
/// Pass the [`StagedCopy::source_identity`] of the copy.
/// A regular file is removed only when it still is the file that was copied,
/// so a file that was replaced or modified after the copy is kept.
///
/// # Errors
/// Returns `InvalidInput` if the source changed since it was copied, or any I/O error from removing it.
pub fn remove_copied_source(source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()> {
    identity.map_or_else(
        || remove_file_or_symlink(source),
        |identity| dispose_verified_regular_file_with(source, identity, remove_file_or_read_only_file),
    )
}

/// Stage a copy whose bytes are moved by `write`, which returns the number of bytes it wrote.
///
/// Everything around the bytes is shared by the plain and the pipelined copy:
/// the checks, the temporary file, the source identity, and the metadata.
pub(super) fn stage_copy_with(
    source: &Path,
    target: &Path,
    options: CopyOptions,
    write: impl FnOnce(CopyFiles<'_>) -> io::Result<u64>,
) -> io::Result<StagedCopy> {
    #[cfg(unix)]
    if fs::symlink_metadata(source)?.file_type().is_symlink() {
        return stage_symlink(source, target);
    }
    if !options.is_move && paths_refer_to_same_file(source, target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Cannot copy {} onto the same file at {}",
                source.display(),
                target.display()
            ),
        ));
    }

    let is_symlink = fs::symlink_metadata(source)?.file_type().is_symlink();
    let source_file = fs::File::open(source)?;
    let identity = RegularFileIdentity::from_open_file(&source_file)?;
    let metadata = source_file.metadata()?;
    let (written_file, temporary_path) = create_unique_sibling_file(target, STAGED_COPY_EXTENSION, None)?;
    // The staged copy owns the temporary file from here on, so every early return below removes it.
    let mut staged = StagedCopy {
        temporary_path: Some(temporary_path.clone()),
        target: target.to_path_buf(),
        bytes: 0,
        source_identity: (!is_symlink).then_some(identity),
    };

    let result = write(CopyFiles {
        source: &source_file,
        target: &written_file,
        source_path: source,
        target_path: &temporary_path,
        source_identity: identity,
        source_size: metadata.len(),
    })
    .and_then(|bytes| {
        if RegularFileIdentity::from_open_file(&source_file)? != identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Source file changed while copying: {}", source.display()),
            ));
        }
        // Writing a stream changes the modification time, so the times follow the streams.
        #[cfg(windows)]
        if options.streams {
            copy_streams(source, &temporary_path)?;
        }
        written_file.set_times(copied_times(&metadata)?)?;
        if options.flush {
            written_file.sync_all()?;
        }
        Ok(bytes)
    });
    // Windows cannot remove a file that is open, so the handle closes before the staged copy may be dropped.
    drop(written_file);
    staged.bytes = result?;
    #[cfg(windows)]
    copy_attributes(&metadata, &temporary_path)?;
    #[cfg(not(windows))]
    fs::set_permissions(&temporary_path, metadata.permissions())?;
    Ok(staged)
}

/// The times of the source that a copy keeps: the modification time, and on Windows also the creation time.
pub(super) fn copied_times(metadata: &fs::Metadata) -> io::Result<fs::FileTimes> {
    let times = fs::FileTimes::new().set_modified(metadata.modified()?);
    #[cfg(windows)]
    let times = times.set_created(metadata.created()?);
    Ok(times)
}

/// Copy the bytes of the open source to the open temporary file, reporting them to `progress` when provided.
fn write_contents(files: &CopyFiles<'_>, progress: Option<CopyProgress<'_>>) -> io::Result<u64> {
    let (mut source, mut target) = (files.source, files.target);
    if let Some(progress) = progress {
        progress_copy::copy_with_progress(&mut source, &mut target, progress)
    } else {
        io::copy(&mut source, &mut target)
    }
}

/// Decide what the policy says about an existing target before any bytes are copied.
///
/// Returns true when the target exists and is skipped.
fn target_is_skipped(source: &Path, target: &Path, policy: OverwritePolicy) -> io::Result<bool> {
    let Ok(metadata) = fs::symlink_metadata(target) else {
        return Ok(false);
    };
    if paths_refer_to_same_file(source, target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cannot copy {} onto itself", source.display()),
        ));
    }
    match policy {
        OverwritePolicy::Skip => Ok(true),
        OverwritePolicy::Error => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("Target already exists: {}", target.display()),
        )),
        OverwritePolicy::Overwrite if metadata.is_dir() => Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("Refusing to replace existing directory: {}", target.display()),
        )),
        OverwritePolicy::Overwrite => Ok(false),
    }
}

/// Recreate a symbolic link in a temporary sibling of `target`.
#[cfg(unix)]
fn stage_symlink(source: &Path, target: &Path) -> io::Result<StagedCopy> {
    let link_target = fs::read_link(source)?;
    let temporary_path = super::unique_sibling_path(target, STAGED_COPY_EXTENSION);
    std::os::unix::fs::symlink(link_target, &temporary_path)?;
    Ok(StagedCopy {
        temporary_path: Some(temporary_path),
        target: target.to_path_buf(),
        bytes: 0,
        source_identity: None,
    })
}

/// Remove a file, clearing the read-only flag that would make Windows refuse.
fn remove_file_or_read_only_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut permissions = fs::symlink_metadata(path)?.permissions();
        if permissions.readonly() {
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "clearing the read-only flag is intended here"
            )]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
        }
    }
    remove_file_or_symlink(path)
}

#[cfg(test)]
mod test_copy_file_with_progress {
    use std::cell::Cell;
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::test_support::TempTree;

    const OVERWRITE: CopyOptions = CopyOptions::new(OverwritePolicy::Overwrite);

    #[test]
    fn copies_a_file_into_a_nested_tree_and_reports_its_bytes() {
        let tree = TempTree::new();
        let content = vec![3_u8; 2 * 1024 * 1024 + 17];
        let source = tree.file_with("in/show/episode.mkv", &content);
        tree.dir("out/show/season");
        let target = tree.join("out/show/season/episode.mkv");
        let reported = Cell::new(0);

        let outcome = copy_file_with_progress(
            &source,
            &target,
            CopyOptions::new(OverwritePolicy::Error),
            Some(&|bytes| {
                reported.set(reported.get() + bytes);
                true
            }),
        )
        .unwrap();

        assert_eq!(outcome, CopyOutcome::Copied(content.len() as u64));
        assert_eq!(reported.get(), content.len() as u64);
        assert!(fs::read(&target).unwrap() == content);
        assert_eq!(tree.files(), ["in/show/episode.mkv", "out/show/season/episode.mkv"]);
    }

    #[test]
    fn copies_an_empty_file_without_a_progress_callback() {
        let tree = TempTree::with_entries(&["empty.txt"]);
        let target = tree.join("copy.txt");

        let outcome = copy_file_with_progress(&tree.join("empty.txt"), &target, OVERWRITE, None).unwrap();

        assert_eq!(outcome, CopyOutcome::Copied(0));
        assert_eq!(tree.files(), ["copy.txt", "empty.txt"]);
    }

    #[test]
    fn an_existing_target_follows_the_policy() {
        for (policy, expected_kind, expected_content) in [
            (OverwritePolicy::Skip, Ok(CopyOutcome::SkippedExisting), "old"),
            (OverwritePolicy::Overwrite, Ok(CopyOutcome::Copied(3)), "new"),
            (OverwritePolicy::Error, Err(io::ErrorKind::AlreadyExists), "old"),
        ] {
            let tree = TempTree::new();
            let source = tree.file_with("source.txt", "new");
            let target = tree.file_with("target.txt", "old");

            let outcome = copy_file_with_progress(&source, &target, CopyOptions::new(policy), None);

            assert_eq!(outcome.map_err(|error| error.kind()), expected_kind, "{policy:?}");
            assert_eq!(tree.read("target.txt"), expected_content, "{policy:?}");
            assert_eq!(tree.read("source.txt"), "new", "{policy:?}");
            assert_eq!(tree.files().len(), 2, "{policy:?}");
        }
    }

    #[test]
    fn a_directory_target_is_never_replaced() {
        let tree = TempTree::with_entries(&["source.txt", "target/inside.txt"]);
        let before = tree.snapshot();

        let error =
            copy_file_with_progress(&tree.join("source.txt"), &tree.join("target"), OVERWRITE, None).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::IsADirectory);
        assert_eq!(tree.snapshot(), before);
    }

    #[test]
    fn copying_a_file_onto_itself_fails_and_keeps_it() {
        let tree = TempTree::new();
        let source = tree.file_with("file.txt", "content");

        for policy in [
            OverwritePolicy::Skip,
            OverwritePolicy::Overwrite,
            OverwritePolicy::Error,
        ] {
            let error = copy_file_with_progress(&source, &source, CopyOptions::new(policy), None).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(tree.snapshot(), ["file.txt: content"]);
    }

    #[test]
    fn a_directory_source_fails_without_leaving_a_file() {
        let tree = TempTree::with_entries(&["directory/"]);

        copy_file_with_progress(&tree.join("directory"), &tree.join("copy"), OVERWRITE, None).unwrap_err();

        assert_eq!(tree.snapshot(), ["directory/"]);
    }

    #[test]
    fn a_stopped_copy_leaves_nothing_behind() {
        for existing in [None, Some("old")] {
            let tree = TempTree::new();
            let source = tree.file_with("source.bin", vec![1_u8; 3 * 1024 * 1024]);
            let target = tree.join("target.bin");
            if let Some(content) = existing {
                tree.file_with("target.bin", content);
            }
            let files_before = tree.files();

            let error = copy_file_with_progress(&source, &target, OVERWRITE, Some(&|_| false)).unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(tree.files(), files_before);
            if let Some(content) = existing {
                assert_eq!(tree.read("target.bin"), content);
            }
        }
    }

    #[test]
    fn keeps_the_modification_time_and_the_read_only_flag() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567_890);
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).unwrap();
        let target = tree.join("target.txt");

        copy_file_with_progress(&source, &target, OVERWRITE.with_flush(true), None).unwrap();

        let metadata = fs::metadata(&target).unwrap();
        assert_eq!(metadata.modified().unwrap(), modified);
        assert!(metadata.permissions().readonly());

        // A read-only source is still removed by a move.
        let staged = stage_file_copy(&source, &tree.join("moved.txt"), OVERWRITE, None).unwrap();
        let identity = staged.source_identity();
        staged.publish(OverwritePolicy::Error).unwrap();
        remove_copied_source(&source, identity).unwrap();
        assert_eq!(tree.files(), ["moved.txt", "target.txt"]);
    }

    #[cfg(windows)]
    #[test]
    fn keeps_the_creation_time_the_streams_and_the_attributes() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        fs::write(format!("{}:Zone.Identifier", source.display()), "[ZoneTransfer]").unwrap();
        let created = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1_100_000_000);
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(created).set_modified(modified))
            .unwrap();

        for (name, streams) in [("with.txt", true), ("without.txt", false)] {
            let target = tree.join(name);
            copy_file_with_progress(&source, &target, OVERWRITE.with_streams(streams), None).unwrap();

            let metadata = fs::metadata(&target).unwrap();
            assert_eq!(metadata.created().unwrap(), created);
            assert_eq!(metadata.modified().unwrap(), modified);
            assert_eq!(
                metadata.file_attributes(),
                fs::metadata(&source).unwrap().file_attributes()
            );
            let stream = fs::read_to_string(format!("{}:Zone.Identifier", target.display()));
            assert_eq!(stream.ok().as_deref(), streams.then_some("[ZoneTransfer]"));
        }
    }

    #[test]
    fn an_observer_sees_every_byte_of_the_source_once() {
        let tree = TempTree::new();
        let content: Vec<u8> = (0..3 * 1024 * 1024 + 17)
            .map(|index: u32| index.to_le_bytes()[0])
            .collect();
        for (name, content) in [("large.bin", content), ("empty.bin", Vec::new())] {
            let source = tree.file_with(name, &content);
            let mut observed = Vec::new();
            let reported = std::cell::Cell::new(0);

            let staged = stage_file_copy_observed(
                &source,
                &tree.join("target.bin"),
                OVERWRITE,
                &mut |chunk| observed.extend_from_slice(chunk),
                &|bytes| {
                    reported.set(reported.get() + bytes);
                    true
                },
            )
            .unwrap();

            assert!(observed == content, "{name}");
            assert!(fs::read(staged.path()).unwrap() == content, "{name}");
            assert_eq!(staged.bytes(), reported.get());
            assert_eq!(reported.get(), content.len() as u64);
        }
    }

    #[test]
    fn only_a_move_may_replace_a_link_to_its_source() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let link = tree.join("link.txt");
        fs::hard_link(&source, &link).unwrap();

        let error = stage_file_copy(&source, &link, OVERWRITE, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let staged = stage_file_copy(&source, &link, OVERWRITE.with_move(true), None).unwrap();
        let identity = staged.source_identity();
        staged.publish(OverwritePolicy::Overwrite).unwrap();
        remove_copied_source(&source, identity).unwrap();
        assert_eq!(tree.snapshot(), ["link.txt: content"]);
    }

    #[test]
    fn a_symlink_source_is_copied_by_the_rules_of_the_platform() {
        let tree = TempTree::new();
        tree.file_with("real/file.txt", "content");
        if tree.try_symlink("real/file.txt", "link.txt").is_none() {
            return;
        }
        let link = tree.join("link.txt");
        let target = tree.join("copy.txt");

        let staged = stage_file_copy(&link, &target, OVERWRITE, None).unwrap();
        assert_eq!(staged.source_identity(), None);
        staged.publish(OverwritePolicy::Error).unwrap();

        assert_eq!(tree.read("copy.txt"), "content");
        let is_link = fs::symlink_metadata(&target).unwrap().file_type().is_symlink();
        assert_eq!(is_link, cfg!(unix));

        remove_copied_source(&link, None).unwrap();
        assert!(!tree.exists("link.txt"));
        assert_eq!(tree.read("real/file.txt"), "content");
    }
}

#[cfg(test)]
mod test_staged_copy {
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;
    use crate::test_support::TempTree;

    const OPTIONS: CopyOptions = CopyOptions::new(OverwritePolicy::Error);

    #[test]
    fn a_dropped_copy_is_removed_and_a_published_one_stays() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let target = tree.join("target.txt");

        let staged = stage_file_copy(&source, &target, OPTIONS, None).unwrap();
        assert_eq!(staged.bytes(), 7);
        assert_eq!(fs::read(staged.path()).unwrap(), b"content");
        assert!(!target.exists());
        drop(staged);
        assert_eq!(tree.files(), ["source.txt"]);

        let staged = stage_file_copy(&source, &target, OPTIONS, None).unwrap();
        assert_eq!(staged.publish(OverwritePolicy::Error).unwrap(), CopyOutcome::Copied(7));
        assert_eq!(tree.snapshot(), ["source.txt: content", "target.txt: content"]);
    }

    #[test]
    fn a_target_that_appears_before_publishing_follows_the_policy() {
        for (policy, expected) in [
            (OverwritePolicy::Skip, "other"),
            (OverwritePolicy::Error, "other"),
            (OverwritePolicy::Overwrite, "content"),
        ] {
            let tree = TempTree::new();
            let source = tree.file_with("source.txt", "content");
            let staged = stage_file_copy(&source, &tree.join("target.txt"), OPTIONS, None).unwrap();
            tree.file_with("target.txt", "other");

            let outcome = staged.publish(policy);

            assert_eq!(outcome.is_err(), policy == OverwritePolicy::Error);
            assert_eq!(tree.read("target.txt"), expected);
            assert_eq!(tree.files(), ["source.txt", "target.txt"]);
        }
    }

    #[test]
    fn a_copy_that_could_not_be_published_can_be_published_again() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let target = tree.file_with("target.txt", "other");
        let mut staged = stage_file_copy(&source, &target, OPTIONS, None).unwrap();

        staged.try_publish(OverwritePolicy::Error).unwrap_err();
        assert_eq!(
            staged.try_publish(OverwritePolicy::Skip).unwrap(),
            CopyOutcome::SkippedExisting
        );
        assert_eq!(fs::read(staged.path()).unwrap(), b"content");
        assert_eq!(tree.read("target.txt"), "other");

        fs::remove_file(&target).unwrap();
        for _ in 0..2 {
            assert_eq!(
                staged.try_publish(OverwritePolicy::Error).unwrap(),
                CopyOutcome::Copied(7)
            );
        }
        assert_eq!(staged.discard(), None);
        assert_eq!(tree.snapshot(), ["source.txt: content", "target.txt: content"]);
    }

    #[test]
    fn a_discarded_copy_is_removed() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let staged = stage_file_copy(&source, &tree.join("target.txt"), OPTIONS, None).unwrap();
        assert_eq!(staged.discard(), None);
        assert_eq!(tree.files(), ["source.txt"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_copy_that_another_program_has_open_is_named_when_it_is_discarded() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let staged = stage_file_copy(&source, &tree.join("target.txt"), OPTIONS, None).unwrap();
        // Without sharing, no other program may delete the file.
        let opened = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(staged.path())
            .unwrap();
        assert_eq!(staged.discard(), Some(tree.join("target.txt.copy-tmp")));
        drop(opened);
    }

    #[test]
    fn existing_temporary_files_are_left_alone() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        tree.file_with("target.txt.copy-tmp", "someone else");

        stage_file_copy(&source, &tree.join("target.txt"), OPTIONS, None)
            .unwrap()
            .publish(OverwritePolicy::Error)
            .unwrap();

        assert_eq!(tree.read("target.txt.copy-tmp"), "someone else");
        assert_eq!(tree.read("target.txt"), "content");
    }

    #[test]
    fn a_source_that_changes_during_the_copy_is_rejected() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");

        let error = stage_copy_with(&source, &tree.join("target.txt"), OPTIONS, |_| {
            fs::write(&source, "changed content")?;
            Ok(7)
        })
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(tree.files(), ["source.txt"]);
    }

    #[test]
    fn a_source_that_changes_after_the_copy_is_not_removed() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let staged = stage_file_copy(&source, &tree.join("target.txt"), OPTIONS, None).unwrap();
        let identity = staged.source_identity();
        staged.publish(OverwritePolicy::Error).unwrap();
        fs::write(&source, "changed after the copy").unwrap();

        remove_copied_source(&source, identity).unwrap_err();

        assert_eq!(tree.read("source.txt"), "changed after the copy");
    }
}

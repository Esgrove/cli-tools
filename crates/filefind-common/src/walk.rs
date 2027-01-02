//! Parallel directory walking for roots that have no readable MFT, such as network shares and non-NTFS drives.
//!
//! [`walk_directory`] lists a directory tree on a dedicated thread pool,
//! applying the [`IndexScope`] exclusion rules before an entry is kept,
//! and returns the entries as [`ScanEntry`] values sorted by path.
//! The [`DirectoryReader`] trait lets tests and benchmarks replace the file system,
//! for example to model the latency of a network share.
//! [`fill_file_metadata`] reads the sizes and times of already listed entries on a pool of the same kind,
//! for scans whose listing carries neither, such as an MFT enumeration.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::SystemTime;

use anyhow::{Context, Result};
use rayon::prelude::*;
use tracing::{debug, warn};

use crate::normalize_drive_root;
use crate::scope::{IndexScope, path_to_utf8};
use crate::types::FileEntry;

/// Default number of directories read at the same time.
///
/// Directory reads mostly wait on the disk or the network,
/// so more threads than cores hide HDD seek and network round trip latency.
pub const DEFAULT_WALK_THREADS: usize = 32;

/// Default number of files whose size and times are read at the same time.
///
/// A metadata read of a cached file is kernel work that contends on shared locks.
/// On a 16 core machine the reads are fastest on 6 to 8 threads, and slower again on more.
pub const DEFAULT_METADATA_THREADS: usize = 8;

/// Entry from a directory walk.
#[derive(Debug, Clone)]
pub struct ScanEntry {
    /// Full path to the file or directory.
    pub path: PathBuf,

    /// File or directory name.
    pub name: String,

    /// Whether this is a directory.
    pub is_directory: bool,

    /// File size in bytes (0 for directories).
    pub size: u64,

    /// Last modified time.
    pub modified: Option<SystemTime>,

    /// Creation time.
    pub created: Option<SystemTime>,
}

/// Size and times of a file, read for an entry that was listed without them.
///
/// The default stands for a file that cannot be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileMetadata {
    /// File size in bytes.
    pub size: u64,

    /// Creation time.
    pub created_time: Option<SystemTime>,

    /// Last modified time.
    pub modified_time: Option<SystemTime>,
}

/// One entry a [`DirectoryReader`] listed, with the metadata the walk keeps.
#[derive(Debug, Clone)]
pub struct DirectoryItem {
    /// Full path to the entry.
    pub path: PathBuf,

    /// Whether the entry is a directory, which the walk then descends into.
    pub is_directory: bool,

    /// Size in bytes of a regular file, 0 for anything else.
    pub size: u64,

    /// Last modified time.
    pub modified: Option<SystemTime>,

    /// Creation time.
    pub created: Option<SystemTime>,
}

/// Result of walking a directory tree, including any directories whose listing was incomplete.
#[derive(Debug, Clone, Default)]
pub struct WalkReport {
    /// Sorted entries discovered during the walk.
    pub entries: Vec<ScanEntry>,
    /// Directories that could not be read or had entry read errors, sorted for deterministic pruning guards.
    pub incomplete_directories: Vec<PathBuf>,
}

/// Reader of [`std::fs`] directories, taking entry metadata from the directory listing where the platform provides it.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileSystemReader;

/// Lists the entries of one directory for [`walk_directory_with`].
pub trait DirectoryReader: Sync {
    /// List the entries of `directory` for which `include` returns true.
    ///
    /// # Errors
    /// The outer error means the directory could not be read.
    /// An inner error means one entry could not be read.
    fn read_directory(
        &self,
        directory: &Path,
        include: &(dyn Fn(&Path) -> bool + Sync),
    ) -> io::Result<Vec<io::Result<DirectoryItem>>>;
}

/// Entries and subdirectories of one listed directory.
struct DirectoryListing {
    /// Entries kept from the directory.
    entries: Vec<ScanEntry>,
    /// Subdirectories to read next.
    subdirectories: Vec<PathBuf>,
    /// Whether at least one entry in this directory failed to read.
    had_entry_errors: bool,
}

/// State shared by every directory read of one walk.
struct WalkContext<'walk, R> {
    /// Reader of the directories.
    reader: &'walk R,
    /// Filter that keeps UTF-8 paths the index scope does not exclude.
    include: &'walk (dyn Fn(&Path) -> bool + Sync),
    /// Receives the entries of each directory as soon as it has been read.
    sender: mpsc::Sender<Vec<ScanEntry>>,
    /// Number of directories that could not be read.
    failed_directories: AtomicUsize,
    /// Directories that failed to read or had entry-level read errors.
    incomplete_directories: Mutex<Vec<PathBuf>>,
}

impl ScanEntry {
    /// Convert to a `FileEntry` for database storage, consuming self.
    #[must_use]
    pub fn into_file_entry(self, volume_id: i64) -> FileEntry {
        FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: self.name,
            full_path: self
                .path
                .into_os_string()
                .into_string()
                .unwrap_or_else(|os_string| os_string.to_string_lossy().into_owned()),
            is_directory: self.is_directory,
            size: self.size,
            created_time: self.created,
            modified_time: self.modified,
            mft_reference: None,
        }
    }
}

impl DirectoryReader for FileSystemReader {
    fn read_directory(
        &self,
        directory: &Path,
        include: &(dyn Fn(&Path) -> bool + Sync),
    ) -> io::Result<Vec<io::Result<DirectoryItem>>> {
        let mut items = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let item = entry.and_then(|entry| {
                let path = entry.path();
                if !include(&path) {
                    return Ok(None);
                }
                let metadata = entry.metadata()?;
                Ok(Some(DirectoryItem {
                    path,
                    is_directory: metadata.is_dir(),
                    size: if metadata.is_file() { metadata.len() } else { 0 },
                    modified: metadata.modified().ok(),
                    created: metadata.created().ok(),
                }))
            });
            match item {
                Ok(Some(item)) => items.push(Ok(item)),
                Ok(None) => {}
                Err(error) => items.push(Err(error)),
            }
        }
        Ok(items)
    }
}

/// Walk `root` with the default thread count and the file system reader.
///
/// The root itself is the first entry, and entries excluded by `scope` are left out.
/// Subdirectories that cannot be read are skipped with a warning.
///
/// # Errors
/// Returns an error if `root` is not valid UTF-8 or cannot be read.
pub fn walk_directory(root: &Path, scope: &IndexScope) -> Result<Vec<ScanEntry>> {
    walk_directory_with(root, scope, &FileSystemReader, DEFAULT_WALK_THREADS)
}

/// Walk `root` with the default thread count and return both entries and any incomplete directories.
///
/// # Errors
/// Returns an error if `root` is not valid UTF-8, cannot be read, or the thread pool cannot start.
pub fn walk_directory_report(root: &Path, scope: &IndexScope) -> Result<WalkReport> {
    walk_directory_report_with(root, scope, &FileSystemReader, DEFAULT_WALK_THREADS)
}

/// Walk `root` reading directories through `reader` on a pool of `threads` threads.
///
/// # Errors
/// Returns an error if `root` is not valid UTF-8, cannot be read, or the thread pool cannot start.
pub fn walk_directory_with(
    root: &Path,
    scope: &IndexScope,
    reader: &impl DirectoryReader,
    threads: usize,
) -> Result<Vec<ScanEntry>> {
    walk_directory_report_with(root, scope, reader, threads).map(|report| report.entries)
}

/// Walk `root` reading directories through `reader` and return entries alongside any incomplete directories.
///
/// # Errors
/// Returns an error if `root` is not valid UTF-8, cannot be read, or the thread pool cannot start.
pub fn walk_directory_report_with(
    root: &Path,
    scope: &IndexScope,
    reader: &impl DirectoryReader,
    threads: usize,
) -> Result<WalkReport> {
    debug!("{} Starting file scan", root.display());

    let root = normalize_drive_root(root);
    let root_str = path_to_utf8(&root)?;
    let include = |path: &Path| {
        path.to_str().map_or_else(
            || {
                warn!("Skipping non-UTF-8 path during scan: {}", path.display());
                false
            },
            |path_str| !scope.is_excluded(path_str, Some(root_str)),
        )
    };

    let root_items = reader
        .read_directory(&root, &include)
        .with_context(|| format!("Cannot scan directory root {}", root.display()))?;

    let mut entries = Vec::new();
    if let Ok(metadata) = std::fs::metadata(&root) {
        entries.push(ScanEntry {
            path: root.clone(),
            name: root
                .file_name()
                .map_or_else(|| root_str.to_string(), |name| name.to_string_lossy().into_owned()),
            is_directory: metadata.is_dir(),
            size: 0,
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
        });
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|index| format!("filefind-walk-{index}"))
        .build()
        .context("Failed to start the directory walk thread pool")?;

    let root_listing = collect_directory(&root, root_items);
    entries.extend(root_listing.entries);
    let mut initial_incomplete = Vec::new();
    if root_listing.had_entry_errors {
        initial_incomplete.push(root.clone());
    }

    let (sender, receiver) = mpsc::channel();
    let context = WalkContext {
        reader,
        include: &include,
        sender,
        failed_directories: AtomicUsize::new(0),
        incomplete_directories: Mutex::new(initial_incomplete),
    };
    pool.scope(|walk_scope| {
        for subdirectory in root_listing.subdirectories {
            spawn_directory_read(walk_scope, &context, subdirectory);
        }
    });
    let failed_directories = context.failed_directories.load(Ordering::Relaxed);
    let mut incomplete_directories = context
        .incomplete_directories
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drop(context.sender);
    for directory_entries in receiver {
        entries.extend(directory_entries);
    }

    if failed_directories > 0 {
        warn!(
            "Skipped {} unreadable subdirectories under {}, remaining readable entries were indexed",
            failed_directories,
            root.display()
        );
    }

    // Comparing the path strings gives the same deterministic order as comparing components,
    // at a fraction of the cost, since a component comparison parses both paths on every call.
    entries.sort_unstable_by(|left, right| left.path.as_os_str().cmp(right.path.as_os_str()));
    incomplete_directories.sort_unstable();
    incomplete_directories.dedup();
    Ok(WalkReport {
        entries,
        incomplete_directories,
    })
}

/// Set the size and the times of every file in `entries` to what `read_metadata` returns for its full path.
///
/// Directories keep what they have, and `read_metadata` is never called for them.
/// Each read is one file system call that mostly waits on the kernel or the disk,
/// so the calls run side by side on a dedicated pool of `threads` threads,
/// which also keeps them off the shared pool that answers searches.
/// With one thread the files are read on the calling thread in entry order.
///
/// # Errors
/// Returns an error if the thread pool cannot start.
pub fn fill_file_metadata(
    entries: &mut [FileEntry],
    threads: usize,
    read_metadata: impl Fn(&str) -> FileMetadata + Sync,
) -> Result<()> {
    let read_entry = |entry: &mut FileEntry| {
        if !entry.is_directory {
            let metadata = read_metadata(&entry.full_path);
            entry.size = metadata.size;
            entry.created_time = metadata.created_time;
            entry.modified_time = metadata.modified_time;
        }
    };
    if threads <= 1 {
        entries.iter_mut().for_each(read_entry);
        return Ok(());
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("filefind-metadata-{index}"))
        .build()
        .context("Failed to start the file metadata thread pool")?;
    pool.install(|| entries.par_iter_mut().for_each(read_entry));
    Ok(())
}

/// Read `directory` on the walk pool, then queue each of its subdirectories as its own read.
///
/// A subdirectory starts as soon as its parent has been listed,
/// so a slow directory never holds back the reads of other directories.
fn spawn_directory_read<'walk, R: DirectoryReader>(
    walk_scope: &rayon::Scope<'walk>,
    context: &'walk WalkContext<'walk, R>,
    directory: PathBuf,
) {
    walk_scope.spawn(
        move |inner_scope| match context.reader.read_directory(&directory, context.include) {
            Ok(items) => {
                let listing = collect_directory(&directory, items);
                if listing.had_entry_errors
                    && let Ok(mut incomplete) = context.incomplete_directories.lock()
                {
                    incomplete.push(directory);
                }
                for subdirectory in listing.subdirectories {
                    spawn_directory_read(inner_scope, context, subdirectory);
                }
                // The receiver outlives the walk scope, so sending cannot fail.
                let _ = context.sender.send(listing.entries);
            }
            Err(error) => {
                warn!("Error reading directory {}: {error}", directory.display());
                context.failed_directories.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut incomplete) = context.incomplete_directories.lock() {
                    incomplete.push(directory);
                }
            }
        },
    );
}

/// Turn the items read from `directory` into scan entries, skipping each entry that could not be read.
fn collect_directory(directory: &Path, items: Vec<io::Result<DirectoryItem>>) -> DirectoryListing {
    let mut entries = Vec::with_capacity(items.len());
    let mut subdirectories = Vec::new();
    let mut had_entry_errors = false;
    for item in items {
        let item = match item {
            Ok(item) => item,
            Err(error) => {
                warn!("Skipping unreadable entry in {}: {error}", directory.display());
                had_entry_errors = true;
                continue;
            }
        };
        let Some(name) = item
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToString::to_string)
        else {
            warn!("Skipping non-UTF-8 entry name during scan: {}", item.path.display());
            continue;
        };
        if item.is_directory {
            subdirectories.push(item.path.clone());
        }
        entries.push(ScanEntry {
            path: item.path,
            name,
            is_directory: item.is_directory,
            size: item.size,
            modified: item.modified,
            created: item.created,
        });
    }
    DirectoryListing {
        entries,
        subdirectories,
        had_entry_errors,
    }
}

#[cfg(test)]
mod test_helpers {
    use std::path::Path;

    use anyhow::Result;

    use super::{ScanEntry, walk_directory};
    use crate::scope::IndexScope;

    /// Walk `root` as the only configured root with `exclude_patterns`.
    pub fn walk(root: &Path, exclude_patterns: &[String]) -> Result<Vec<ScanEntry>> {
        let scope = IndexScope::new(
            vec![root.to_string_lossy().into_owned()],
            exclude_patterns.to_vec(),
            Vec::new(),
        );
        walk_directory(root, &scope)
    }
}

#[cfg(test)]
mod test_scan_entry {
    use std::path::PathBuf;
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn test_scan_entry_to_file_entry() {
        let entry = ScanEntry {
            path: PathBuf::from("C:\\test\\document.pdf"),
            name: "document.pdf".to_string(),
            is_directory: false,
            size: 1024,
            modified: None,
            created: None,
        };

        let file_entry = entry.into_file_entry(1);
        assert_eq!(file_entry.name, "document.pdf");
        assert_eq!(file_entry.volume_id, 1);
        assert!(!file_entry.is_directory);
        assert_eq!(file_entry.size, 1024);
    }

    #[test]
    fn test_scan_entry_to_file_entry_with_timestamps() {
        let now = SystemTime::now();
        let created = now;
        let modified = now;

        let entry = ScanEntry {
            path: PathBuf::from("C:\\folder\\file.txt"),
            name: "file.txt".to_string(),
            is_directory: false,
            size: 500,
            modified: Some(modified),
            created: Some(created),
        };

        let file_entry = entry.into_file_entry(42);
        assert_eq!(file_entry.volume_id, 42);
        assert!(file_entry.created_time.is_some());
        assert!(file_entry.modified_time.is_some());
        assert_eq!(file_entry.size, 500);
    }

    #[test]
    fn test_scan_entry_to_file_entry_directory() {
        let entry = ScanEntry {
            path: PathBuf::from("C:\\folder"),
            name: "folder".to_string(),
            is_directory: true,
            size: 0,
            modified: None,
            created: None,
        };

        let file_entry = entry.into_file_entry(1);
        assert!(file_entry.is_directory);
        assert_eq!(file_entry.size, 0);
        assert_eq!(file_entry.full_path, "C:\\folder");
    }

    #[test]
    fn test_scan_entry_clone() {
        let entry = ScanEntry {
            path: PathBuf::from("C:\\test.txt"),
            name: "test.txt".to_string(),
            is_directory: false,
            size: 100,
            modified: Some(SystemTime::now()),
            created: None,
        };

        let cloned = entry.clone();
        assert_eq!(entry.name, cloned.name);
        assert_eq!(entry.path, cloned.path);
        assert_eq!(entry.size, cloned.size);
        assert_eq!(entry.is_directory, cloned.is_directory);
    }

    #[test]
    fn test_scan_entry_debug() {
        let entry = ScanEntry {
            path: PathBuf::from("C:\\debug.txt"),
            name: "debug.txt".to_string(),
            is_directory: false,
            size: 0,
            modified: None,
            created: None,
        };

        let debug_str = format!("{entry:?}");
        assert!(debug_str.contains("ScanEntry"));
        assert!(debug_str.contains("debug.txt"));
    }

    #[test]
    fn test_scan_entry_with_unicode_name() {
        let entry = ScanEntry {
            path: PathBuf::from("C:\\文档\\文件.txt"),
            name: "文件.txt".to_string(),
            is_directory: false,
            size: 100,
            modified: None,
            created: None,
        };

        let file_entry = entry.into_file_entry(1);
        assert_eq!(file_entry.name, "文件.txt");
        assert!(file_entry.full_path.contains("文档"));
    }

    #[test]
    fn test_scan_entry_with_long_path() {
        let long_name = "a".repeat(200);
        let long_path = format!("C:\\{long_name}");

        let entry = ScanEntry {
            path: PathBuf::from(&long_path),
            name: long_name,
            is_directory: false,
            size: 0,
            modified: None,
            created: None,
        };

        let file_entry = entry.into_file_entry(1);
        assert_eq!(file_entry.name.len(), 200);
        assert_eq!(file_entry.full_path, long_path);
    }
}

#[cfg(test)]
mod test_walk_directory {
    use std::fs;

    use tempfile::tempdir;

    use super::test_helpers::walk;
    use super::*;

    #[test]
    fn missing_root_is_an_error() {
        let temp = tempdir().expect("create temp directory");
        let missing = temp.path().join("missing");

        assert!(walk(&missing, &[]).is_err());
    }

    #[test]
    fn missing_directory_read_is_an_error() {
        let temp = tempdir().expect("create temp directory");
        let missing = temp.path().join("missing");

        assert!(FileSystemReader.read_directory(&missing, &|_| true).is_err());
    }

    #[test]
    fn test_walk() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        // Create some test files
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("file1.txt"), "content").unwrap();
        fs::write(root.join("subdir").join("file2.txt"), "content").unwrap();

        let entries = walk(root, &[]).unwrap();

        // Debug output
        eprintln!("Scanned {} entries from {}", entries.len(), root.display());
        for entry in &entries {
            eprintln!("  - {} (dir={})", entry.name, entry.is_directory);
        }

        // Check that we found the expected files
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"file1.txt"), "Should find file1.txt, got: {names:?}");
        assert!(names.contains(&"file2.txt"), "Should find file2.txt, got: {names:?}");
        assert!(names.contains(&"subdir"), "Should find subdir, got: {names:?}");

        // Verify file entry properties
        let file1 = entries.iter().find(|entry| entry.name == "file1.txt").unwrap();
        assert!(!file1.is_directory);
        assert_eq!(file1.size, 7); // "content" is 7 bytes

        let subdir = entries.iter().find(|entry| entry.name == "subdir").unwrap();
        assert!(subdir.is_directory);
    }

    #[test]
    fn test_scan_directory_empty() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        // Empty directory - but the root itself is included
        let entries = walk(root, &[]).unwrap();

        // Should include the root directory itself
        assert!(!entries.is_empty());
    }

    #[test]
    fn test_scan_directory_with_exclusions() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        // Create files
        fs::write(root.join("keep.txt"), "keep").unwrap();
        fs::write(root.join("skip.tmp"), "skip").unwrap();
        fs::write(root.join("another.txt"), "another").unwrap();

        let entries = walk(root, &["*.tmp".to_string()]).unwrap();

        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"keep.txt"));
        assert!(names.contains(&"another.txt"));
        assert!(!names.contains(&"skip.tmp"));
    }

    #[test]
    fn test_scan_directory_nested_structure() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        // Create nested structure
        fs::create_dir_all(root.join("a").join("b").join("c")).unwrap();
        fs::write(root.join("a").join("file_a.txt"), "a").unwrap();
        fs::write(root.join("a").join("b").join("file_b.txt"), "b").unwrap();
        fs::write(root.join("a").join("b").join("c").join("file_c.txt"), "c").unwrap();

        let entries = walk(root, &[]).unwrap();

        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
        assert!(names.contains(&"c"));
        assert!(names.contains(&"file_a.txt"));
        assert!(names.contains(&"file_b.txt"));
        assert!(names.contains(&"file_c.txt"));
    }

    #[test]
    fn test_scan_directory_file_sizes() {
        let temp = tempdir().unwrap();
        let root = temp.path();

        fs::write(root.join("small.txt"), "x").unwrap();
        fs::write(root.join("medium.txt"), "x".repeat(1000)).unwrap();
        fs::write(root.join("empty.txt"), "").unwrap();

        let entries = walk(root, &[]).unwrap();

        let small = entries.iter().find(|entry| entry.name == "small.txt").unwrap();
        assert_eq!(small.size, 1);

        let medium = entries.iter().find(|entry| entry.name == "medium.txt").unwrap();
        assert_eq!(medium.size, 1000);

        let empty = entries.iter().find(|entry| entry.name == "empty.txt").unwrap();
        assert_eq!(empty.size, 0);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod test_unreadable_child_directory {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::test_helpers::walk;

    #[test]
    fn unreadable_subdirectory_does_not_discard_readable_siblings() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let blocked = root.join("blocked");
        let readable = root.join("readable");
        fs::create_dir_all(&blocked).unwrap();
        fs::create_dir_all(&readable).unwrap();
        fs::write(blocked.join("secret.txt"), "secret").unwrap();
        fs::write(readable.join("visible.txt"), "visible").unwrap();

        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        let result = walk(&root, &[]);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();

        let entries = result.expect("unreadable child directory should not fail entire root scan");
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"visible.txt"), "{names:?}");
    }
}

#[cfg(test)]
mod test_walk_scheduling {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// How long the read of the slow directory waits for the deep fast directory before giving up.
    const WAIT_LIMIT: Duration = Duration::from_secs(2);

    /// Reader that holds the read of "slow" until "fast/a/b/c" has been read.
    struct GatedReader {
        deep_directory: PathBuf,
        deep_read: Mutex<bool>,
        signal: Condvar,
        slow_timed_out: Mutex<bool>,
    }

    impl DirectoryReader for GatedReader {
        fn read_directory(
            &self,
            directory: &Path,
            include: &(dyn Fn(&Path) -> bool + Sync),
        ) -> io::Result<Vec<io::Result<DirectoryItem>>> {
            if directory == self.deep_directory {
                *self.deep_read.lock().unwrap() = true;
                self.signal.notify_all();
            } else if directory.file_name().is_some_and(|name| name == "slow") {
                let timed_out = self
                    .signal
                    .wait_timeout_while(self.deep_read.lock().unwrap(), WAIT_LIMIT, |deep_read| !*deep_read)
                    .unwrap()
                    .1
                    .timed_out();
                *self.slow_timed_out.lock().unwrap() = timed_out;
            }
            FileSystemReader.read_directory(directory, include)
        }
    }

    #[test]
    fn slow_directory_does_not_hold_back_deeper_directories() {
        let tree = TempTree::new();
        tree.file("slow/file.txt");
        tree.file("fast/a/b/c/deep.txt");
        let reader = GatedReader {
            deep_directory: normalize_drive_root(&tree.join("fast/a/b/c")),
            deep_read: Mutex::new(false),
            signal: Condvar::new(),
            slow_timed_out: Mutex::new(false),
        };
        let scope = IndexScope::new(vec![tree.path().to_string_lossy().into_owned()], Vec::new(), Vec::new());

        let entries = walk_directory_with(tree.path(), &scope, &reader, DEFAULT_WALK_THREADS).unwrap();

        assert!(
            !*reader.slow_timed_out.lock().unwrap(),
            "fast/a/b/c was not read while slow was still being read"
        );
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"deep.txt"), "{names:?}");
        assert!(names.contains(&"file.txt"), "{names:?}");
    }
}

#[cfg(test)]
mod test_walk_entry_errors {
    use super::*;

    /// Reader serving one virtual directory that holds a readable file and an entry whose metadata fails.
    struct PartlyUnreadableReader;

    impl DirectoryReader for PartlyUnreadableReader {
        fn read_directory(
            &self,
            directory: &Path,
            _include: &(dyn Fn(&Path) -> bool + Sync),
        ) -> io::Result<Vec<io::Result<DirectoryItem>>> {
            Ok(vec![
                Ok(DirectoryItem {
                    path: directory.join("readable.txt"),
                    is_directory: false,
                    size: 3,
                    modified: None,
                    created: None,
                }),
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "metadata denied")),
            ])
        }
    }

    #[test]
    fn unreadable_entry_keeps_its_readable_siblings() {
        let root = Path::new("virtual-root");
        let scope = IndexScope::new(vec!["virtual-root".to_string()], Vec::new(), Vec::new());

        let entries = walk_directory_with(root, &scope, &PartlyUnreadableReader, 2).unwrap();

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["readable.txt"]);
    }
}

#[cfg(test)]
mod test_walk_order {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn entries_are_sorted_by_path_string_with_the_root_first() {
        let tree = TempTree::new();
        for directory in ["b", "a", "a-b", "c"] {
            for file in ["z.txt", "m.txt", "a.txt"] {
                tree.file(&format!("{directory}/nested/{file}"));
            }
        }
        let scope = IndexScope::new(vec![tree.path().to_string_lossy().into_owned()], Vec::new(), Vec::new());

        let entries = walk_directory_with(tree.path(), &scope, &FileSystemReader, 4).unwrap();

        assert_eq!(entries[0].path, normalize_drive_root(tree.path()));
        assert!(
            entries
                .windows(2)
                .all(|pair| pair[0].path.as_os_str() < pair[1].path.as_os_str()),
            "entries are not in path string order"
        );
        assert_eq!(entries.len(), 1 + 4 * (2 + 3));
    }
}

#[cfg(test)]
mod test_fill_file_metadata {
    use std::time::Duration;

    use super::*;

    /// Size every entry holds before its size is read.
    const UNREAD_SIZE: u64 = 99;

    /// Entry at `full_path` holding the unread size.
    fn entry(full_path: &str, is_directory: bool) -> FileEntry {
        FileEntry {
            id: None,
            volume_id: 0,
            parent_id: None,
            name: full_path.rsplit('/').next().unwrap_or(full_path).to_string(),
            full_path: full_path.to_string(),
            is_directory,
            size: UNREAD_SIZE,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        }
    }

    /// A root directory followed by `count` entries, of which every tenth is a directory.
    fn mixed_entries(count: usize) -> Vec<FileEntry> {
        let mut entries = vec![entry("/root", true)];
        entries.extend((0..count).map(|index| entry(&format!("/root/entry{index}"), index % 10 == 9)));
        entries
    }

    /// What a fake file system reports for `path`, which differs between the generated paths.
    fn fake_metadata(path: &str) -> FileMetadata {
        let size = path
            .bytes()
            .fold(0_u64, |size, byte| size.wrapping_mul(31).wrapping_add(u64::from(byte)));
        let created = SystemTime::UNIX_EPOCH + Duration::from_secs(size % 1_000_000);
        FileMetadata {
            size,
            created_time: Some(created),
            modified_time: Some(created + Duration::from_secs(60)),
        }
    }

    /// The full paths of the files in `entries`, in entry order.
    fn file_paths(entries: &[FileEntry]) -> Vec<String> {
        entries
            .iter()
            .filter(|entry| !entry.is_directory)
            .map(|entry| entry.full_path.clone())
            .collect()
    }

    #[test]
    fn empty_entries_need_no_reads() {
        for threads in [0, 1, 8] {
            let mut entries = Vec::new();
            fill_file_metadata(&mut entries, threads, |_| unreachable!("no entry to read")).unwrap();
            assert_eq!(entries, Vec::new());
        }
    }

    #[test]
    fn every_thread_count_gives_the_sizes_and_times_of_a_sequential_read() {
        let mut expected = mixed_entries(1000);
        for entry in &mut expected {
            if !entry.is_directory {
                let metadata = fake_metadata(&entry.full_path);
                entry.size = metadata.size;
                entry.created_time = metadata.created_time;
                entry.modified_time = metadata.modified_time;
            }
        }
        for threads in [0, 1, 2, 8, 32] {
            let mut entries = mixed_entries(1000);
            fill_file_metadata(&mut entries, threads, fake_metadata).unwrap();
            assert_eq!(entries, expected, "{threads} threads");
        }
    }

    #[test]
    fn metadata_is_read_once_per_file_and_never_for_directories() {
        for threads in [1, 8] {
            let mut entries = mixed_entries(200);
            let requests = Mutex::new(Vec::new());
            fill_file_metadata(&mut entries, threads, |path| {
                requests.lock().unwrap().push(path.to_string());
                FileMetadata {
                    size: 7,
                    ..FileMetadata::default()
                }
            })
            .unwrap();
            let mut requested = requests.into_inner().unwrap();
            requested.sort_unstable();
            let mut files = file_paths(&entries);
            files.sort_unstable();
            assert_eq!(requested, files, "{threads} threads");
            assert!(
                entries
                    .iter()
                    .all(|entry| entry.size == if entry.is_directory { UNREAD_SIZE } else { 7 })
            );
        }
    }

    #[test]
    fn one_thread_reads_in_entry_order() {
        let mut entries = mixed_entries(50);
        let requests = Mutex::new(Vec::new());
        fill_file_metadata(&mut entries, 1, |path| {
            requests.lock().unwrap().push(path.to_string());
            FileMetadata::default()
        })
        .unwrap();
        assert_eq!(requests.into_inner().unwrap(), file_paths(&entries));
    }
}

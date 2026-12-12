//! Content confirmation of same-size duplicate groups for `filefind duplicates --hash`.
//!
//! Files are hashed with the dupefind library,
//! which reuses and fills the BLAKE3 hash cache that dupefind shares in `cli-tools.redb`.
//! The first Ctrl+C stops hashing after the current file and keeps the hashes computed so far,
//! and a second one quits at once.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, bail};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use cli_tools_common::{lowercase_extension, print_yellow};
use cli_tools_dupefind::DupeFileInfo;
use cli_tools_dupefind::hash::{HashProgressObserver, HashSearchOutcome, find_cached_hash_matches};
use cli_tools_media::scan_cache::ScanCache;
use filefind_common::types::FileEntry;

/// Template of the byte progress bar shown while hashing.
const HASH_PROGRESS_TEMPLATE: &str = "{spinner:.green} [{bar:40.cyan/blue}] {bytes}/{total_bytes} {msg}";

/// Set by the Ctrl+C handler when hashing should stop after the current file.
static ABORT_REQUESTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// An index entry with the key of the size group it came from.
struct KeyedEntry<'group> {
    /// Key of the size group.
    key: &'group String,
    /// The indexed file.
    entry: &'group FileEntry,
}

/// Hash progress observer that drives a byte progress bar and counts the files it could not read.
struct HashProgress {
    /// Bar showing hashed bytes, hidden in tests.
    progress_bar: ProgressBar,
    /// Whether to print every unreadable file instead of only their count.
    verbose: bool,
    /// Number of files that could not be inspected or hashed.
    unreadable_files: usize,
}

impl HashProgress {
    /// Create an observer whose bar is sized once hashing starts.
    fn new(verbose: bool) -> Self {
        let progress_bar = ProgressBar::new(0);
        if cfg!(test) {
            progress_bar.set_draw_target(ProgressDrawTarget::hidden());
        }
        progress_bar.set_style(
            ProgressStyle::default_bar()
                .template(HASH_PROGRESS_TEMPLATE)
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("=>-"),
        );
        Self {
            progress_bar,
            verbose,
            unreadable_files: 0,
        }
    }

    /// Count an unreadable file and print it in verbose mode.
    fn report_unreadable(&mut self, path: &Path, error: &anyhow::Error) {
        self.unreadable_files += 1;
        if self.verbose {
            self.progress_bar
                .suspend(|| print_yellow!("Could not read {}: {error:#}", path.display()));
        }
    }
}

impl HashProgressObserver for HashProgress {
    fn inspect_failed(&mut self, path: &Path, error: &anyhow::Error) {
        self.report_unreadable(path, error);
    }

    fn cache_read_failed(&mut self, error: &anyhow::Error) {
        print_yellow!("Could not read the hash cache: {error}");
    }

    fn cache_lookup_finished(&mut self, hits: usize, misses: usize) {
        if self.verbose {
            println!(
                "Hash cache: {}, {}",
                cli_tools_common::count_label(hits, "hit", "hits"),
                cli_tools_common::count_label(misses, "miss", "misses")
            );
        }
    }

    fn hashing_started(&mut self, _total_files: usize, total_bytes: u64) {
        self.progress_bar.set_length(total_bytes);
    }

    fn file_started(&mut self, position: usize, total_files: usize, path: &Path) {
        self.progress_bar.set_message(format!(
            "[{position}/{total_files}] {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }

    fn bytes_hashed(&mut self, bytes: u64) {
        self.progress_bar.inc(bytes);
    }

    fn hash_failed(&mut self, path: &Path, error: &anyhow::Error) {
        self.report_unreadable(path, error);
    }

    fn cache_write_failed(&mut self, error: &anyhow::Error) {
        print_yellow!("Could not write the hash cache: {error}");
    }

    fn interrupted(&mut self) {
        self.progress_bar
            .suspend(|| print_yellow!("Interrupted, saving the hashes computed so far"));
    }

    fn hashing_finished(&mut self) {
        self.progress_bar.finish_and_clear();
    }
}

/// Split same-size duplicate groups into groups of files with identical contents.
///
/// Only files that share a size with another file are hashed,
/// and hashes cached by an earlier dupefind or filefind run are reused while the file is unchanged.
/// Files that cannot be read, such as files on an offline drive, are left out and counted.
/// Groups are ordered by size, and the files of a group keep the order of `groups`.
///
/// # Errors
/// Returns an error when Ctrl+C interrupts hashing.
pub fn identical_content_groups(
    groups: &[(String, Vec<FileEntry>)],
    verbose: bool,
) -> Result<Vec<(String, Vec<FileEntry>)>> {
    let entries: Vec<KeyedEntry<'_>> = groups
        .iter()
        .flat_map(|(key, files)| files.iter().map(move |entry| KeyedEntry { key, entry }))
        .collect();
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let files: Vec<DupeFileInfo> = entries
        .iter()
        .map(|keyed| {
            let path = Path::new(&keyed.entry.full_path);
            DupeFileInfo::new(
                path.to_path_buf(),
                lowercase_extension(&keyed.entry.full_path).unwrap_or_default(),
            )
        })
        .collect();

    let mut hash_cache = match ScanCache::open() {
        Ok(cache) => Some(cache),
        Err(error) => {
            print_yellow!("Could not open the hash cache: {error}");
            None
        }
    };
    let abort_flag = abort_flag();
    abort_flag.store(false, Ordering::SeqCst);
    let mut progress = HashProgress::new(verbose);

    let outcome = find_cached_hash_matches(&files, hash_cache.as_mut(), &abort_flag, &mut progress);
    if progress.unreadable_files > 0 {
        print_yellow!(
            "Skipped {} that could not be read{}",
            cli_tools_common::count_label(progress.unreadable_files, "file", "files"),
            if verbose { "" } else { ", use --verbose to list them" }
        );
    }
    let HashSearchOutcome::Completed(index_groups) = outcome else {
        bail!("Hashing was interrupted");
    };

    let mut identical_groups: Vec<(String, Vec<FileEntry>)> = index_groups
        .into_iter()
        .filter_map(|indices| {
            let members: Vec<&KeyedEntry<'_>> = indices.iter().filter_map(|index| entries.get(*index)).collect();
            let key = members.first()?.key.clone();
            let files: Vec<FileEntry> = members.iter().map(|keyed| keyed.entry.clone()).collect();
            (files.len() > 1).then_some((key, files))
        })
        .collect();
    identical_groups.sort_by(|left, right| {
        left.0.cmp(&right.0).then_with(|| {
            left.1
                .first()
                .map(|file| &file.full_path)
                .cmp(&right.1.first().map(|file| &file.full_path))
        })
    });
    Ok(identical_groups)
}

/// The abort flag of hashing, installing the Ctrl+C handler on first use.
///
/// The first Ctrl+C sets the flag and the second one exits with status 130.
fn abort_flag() -> Arc<AtomicBool> {
    Arc::clone(ABORT_REQUESTED.get_or_init(|| {
        let flag = Arc::new(AtomicBool::new(false));
        let handler_flag = Arc::clone(&flag);
        let _ = ctrlc::set_handler(move || {
            if handler_flag.swap(true, Ordering::SeqCst) {
                #[expect(
                    clippy::exit,
                    reason = "a second Ctrl+C quits at once like the default interrupt handler"
                )]
                std::process::exit(130);
            }
        });
        flag
    }))
}

#[cfg(test)]
mod test_identical_content_groups {
    use std::fs;

    use cli_tools_common::test_support::TempTree;
    use filefind_common::DuplicateOptions;

    use super::*;

    /// An index entry for a file written into the tree.
    fn entry_for(path: &Path) -> FileEntry {
        let mut entry = FileEntry::new(
            1,
            path.file_name().unwrap().to_string_lossy().into_owned(),
            path.to_string_lossy().into_owned(),
            false,
        );
        entry.size = fs::metadata(path).unwrap().len();
        entry
    }

    #[test]
    fn same_size_group_is_split_by_contents() {
        let tree = TempTree::new();
        let first = tree.file_with("a/first.bin", b"AAAA");
        let copy = tree.file_with("b/copy.dat", b"AAAA");
        let other = tree.file_with("c/other.bin", b"BBBB");
        let key = format!("{:020}", 4);
        let groups = vec![(
            key.clone(),
            vec![entry_for(&first), entry_for(&copy), entry_for(&other)],
        )];

        let identical = identical_content_groups(&groups, false).unwrap();

        assert_eq!(identical.len(), 1);
        assert_eq!(identical[0].0, key);
        assert_eq!(DuplicateOptions::size_of_key(&identical[0].0), Some(4));
        let names: Vec<&str> = identical[0].1.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, vec!["first.bin", "copy.dat"]);
    }

    #[test]
    fn missing_files_are_left_out() {
        let tree = TempTree::new();
        let present = tree.file_with("present.bin", b"same");
        let mut missing = entry_for(&present);
        missing.full_path = tree.join("missing.bin").to_string_lossy().into_owned();
        let groups = vec![(format!("{:020}", 4), vec![entry_for(&present), missing])];

        assert_eq!(identical_content_groups(&groups, false).unwrap(), Vec::new());
    }

    #[test]
    fn no_groups_hash_nothing() {
        assert_eq!(identical_content_groups(&[], false).unwrap(), Vec::new());
    }

    #[test]
    fn failed_inspections_and_hashes_are_counted_as_unreadable() {
        let mut progress = HashProgress::new(false);
        let error = anyhow::anyhow!("offline");

        progress.inspect_failed(Path::new("first.bin"), &error);
        progress.hash_failed(Path::new("second.bin"), &error);
        progress.hash_failed(Path::new("third.bin"), &error);

        assert_eq!(progress.unreadable_files, 3);
    }
}

//! Dot rename implementation for formatting filenames with dot separators.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::{fmt, fs};

use anyhow::{Context, Result, anyhow};
use colored::Colorize;
use indicatif::ProgressBar;
#[cfg(not(test))]
use indicatif::ProgressStyle;
use rayon::prelude::*;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use crate::normalize_extension;
use crate::{DotFormat, DotRenameConfig};
use cli_tools_common::get_normalized_file_name_and_extension;
use cli_tools_common::os_str_to_string;
use cli_tools_common::{OverwritePolicy, PathChange, RenameOutcome, TargetReservations};

#[cfg(not(test))]
const PROGRESS_BAR_CHARS: &str = "=> ";
#[cfg(not(test))]
const PROGRESS_BAR_TEMPLATE: &str = "[{elapsed_precise}] {bar:80.cyan/blue} {pos}/{len} {percent}%";

/// Dot rename handler for formatting filenames with dot separators.
#[derive(Debug, Default)]
pub struct DotRename {
    /// Directory or file the renames start from.
    root: PathBuf,
    /// Formatting and file selection options.
    config: DotRenameConfig,
    /// Whether the input path was given on the command line.
    path_given: bool,
    /// Renames, moves, and removals done so far, for updating file indexes afterwards.
    path_changes: Mutex<Vec<PathChange>>,
    /// Include and exclude patterns, compiled on the first filter check.
    path_filters: OnceLock<PathFilters>,
}

/// Include and exclude patterns compiled once, with the root kind the substring patterns match against.
#[derive(Debug)]
struct PathFilters {
    /// Whether the root was a directory at the first filter check, so substring patterns match the path relative to it.
    root_is_dir: bool,
    /// Compiled include patterns.
    include: Vec<PathPattern>,
    /// Compiled exclude patterns.
    exclude: Vec<PathPattern>,
    /// Compiled OR pre-filter patterns from literal substitutes and removals.
    include_any: Vec<IncludeAnyPattern>,
}

/// One literal pre-filter pattern with its raw text and normalized replacement form.
#[derive(Debug)]
struct IncludeAnyPattern {
    /// Pattern text as configured.
    raw: String,
    /// Pattern normalized with the same separator and case rules as [`DotFormat`].
    normalized: Option<String>,
}

/// Counts of completed and failed operations from one rename batch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RenameBatchCounts {
    /// Paths successfully renamed, merged, or planned in dry-run mode.
    renamed: usize,
    /// Paths that encountered an actual error while renaming, incrementing, or merging.
    failed: usize,
}

/// One include or exclude pattern compiled from the config.
#[derive(Debug)]
enum PathPattern {
    /// A blank pattern, which matches every path.
    MatchAll,
    /// A glob matched case-insensitively against the file name.
    Glob(cli_tools_common::NameFilter),
    /// A glob with invalid syntax, which matches no path.
    InvalidGlob,
    /// A lowercase substring matched against the lowercase relative path.
    Substring(String),
}

/// How to handle the initial destination for a rename.
#[derive(Clone, Copy)]
enum RenameTarget {
    Available,
    MergeDirectory,
    Conflict,
}

/// Result of attempting to rename a single path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SingleRenameOutcome {
    Renamed,
    Skipped,
    Failed,
}

impl DotRename {
    /// Create a new instance with CLI args.
    #[must_use]
    pub const fn new(root: PathBuf, config: DotRenameConfig, path_given: bool) -> Self {
        Self {
            root,
            config,
            path_given,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        }
    }

    /// Take the renames, moves, and removals done so far, leaving the list empty.
    ///
    /// A dry run does nothing, so it records no changes.
    #[must_use]
    pub fn take_path_changes(&self) -> Vec<PathChange> {
        self.path_changes
            .lock()
            .map_or_default(|mut changes| std::mem::take(&mut *changes))
    }

    /// Format a file name using the configured formatting rules.
    #[must_use]
    pub fn format_name(&self, name: &str) -> String {
        self.formatter().format_name(name)
    }

    /// Format a directory name using the configured formatting rules.
    #[must_use]
    pub fn format_directory_name(&self, name: &str) -> String {
        self.formatter().format_directory_name(name)
    }

    /// Format a file with prefix/suffix based on its parent directory.
    #[must_use]
    pub fn format_file_with_parent_prefix_suffix(&self, path: &Path) -> Option<PathBuf> {
        self.formatter().format_file_with_parent_prefix_suffix(path)
    }

    /// Run renaming.
    ///
    /// # Errors
    /// Returns an error if directory renaming is requested but a file was given,
    /// or if file operations fail.
    pub fn run(&mut self) -> Result<()> {
        let root_is_symlink = fs::symlink_metadata(&self.root).is_ok_and(|meta| meta.file_type().is_symlink());
        if self.config.rename_directories {
            if root_is_symlink {
                if !self.root.is_dir() {
                    anyhow::bail!("Cannot rename directories when a file was given as input path");
                }
                if self.config.recurse || !self.path_given {
                    anyhow::bail!("Refusing to traverse symbolic link directory: {}", self.root.display());
                }
            } else if self.root.is_file() {
                anyhow::bail!("Cannot rename directories when a file was given as input path");
            }
        } else if root_is_symlink && self.root.is_dir() {
            anyhow::bail!("Refusing to traverse symbolic link directory: {}", self.root.display());
        }
        let (paths_to_rename, name) = if self.config.rename_directories {
            (self.gather_directories_to_rename(self.path_given), "directories")
        } else {
            (self.gather_files_to_rename()?, "files")
        };

        if self.config.debug {
            println!("{self}");
        }

        if paths_to_rename.is_empty() {
            if self.config.verbose {
                println!("No {name} to rename");
            }
            return Ok(());
        }

        let counts = self.rename_paths(&paths_to_rename);
        let message = format!(
            "{} {}",
            counts.renamed,
            match (self.config.rename_directories, counts.renamed > 1) {
                (true, true) => "directories",
                (true, false) => "directory",
                (false, true) => "files",
                (false, false) => "file",
            }
        );

        if self.config.dryrun {
            println!("Dryrun: would have renamed {message}");
        } else {
            println!("{}", format!("Renamed {message}").green());
        }
        if counts.failed > 0 {
            let (singular, plural) = if self.config.rename_directories {
                ("directory", "directories")
            } else {
                ("file", "files")
            };
            anyhow::bail!(
                "Failed to rename {}",
                cli_tools_common::count_label(counts.failed, singular, plural)
            );
        }
        Ok(())
    }

    /// Create a formatter that borrows the config.
    const fn formatter(&self) -> DotFormat<'_> {
        DotFormat::new(&self.config)
    }

    /// Check configured include/exclude globs and substrings against the entry filename or relative path.
    ///
    /// Glob patterns match against the filename via [`cli_tools_common::NameFilter`].
    /// Plain substring patterns match case-insensitively against the relative path beneath `self.root`
    /// (or the full path for an explicit single file),
    /// so parent directories outside the scan root do not trigger false matches
    /// while subdirectories inside the tree still match.
    fn matches_filters(&self, path: &Path) -> bool {
        let filters = self
            .path_filters
            .get_or_init(|| PathFilters::new(&self.root, &self.config));
        let filename = cli_tools_common::path_to_filename_string(path);
        let relative_cell = OnceCell::new();
        let relative = || {
            relative_cell.get_or_init(|| {
                if filters.root_is_dir {
                    path.strip_prefix(&self.root)
                        .map_or_else(|_| filename.clone(), cli_tools_common::path_to_string)
                } else {
                    cli_tools_common::path_to_string(path)
                }
            })
        };
        let relative_lower = OnceCell::new();
        let matches_pattern = |pattern: &PathPattern| -> bool {
            match pattern {
                PathPattern::MatchAll => true,
                PathPattern::Glob(filter) => filter.matches_name(&filename),
                PathPattern::InvalidGlob => false,
                PathPattern::Substring(substring) => relative_lower
                    .get_or_init(|| relative().to_lowercase())
                    .contains(substring.as_str()),
            }
        };

        let included = filters.include.is_empty() || filters.include.iter().any(&matches_pattern);
        let excluded = filters.exclude.iter().any(&matches_pattern);
        let included_any = filters.include_any.is_empty() || {
            let normalized_filename = OnceCell::new();
            let normalized_relative_parts = OnceCell::new();
            let formatter = self.formatter();
            filters.include_any.iter().any(|pattern| {
                if filename.contains(pattern.raw.as_str())
                    || (filters.root_is_dir && relative().contains(pattern.raw.as_str()))
                {
                    return true;
                }
                let Some(normalized) = pattern.normalized.as_deref() else {
                    return false;
                };
                if normalized_filename
                    .get_or_init(|| formatter.normalize_for_replacement(&filename))
                    .contains(normalized)
                {
                    return true;
                }
                if !filters.root_is_dir {
                    return false;
                }
                normalized_relative_parts
                    .get_or_init(|| {
                        path.strip_prefix(&self.root).map_or_else(
                            |_| Vec::new(),
                            |relative_path| {
                                relative_path
                                    .components()
                                    .filter_map(|component| match component {
                                        Component::Normal(part) => {
                                            Some(formatter.normalize_for_replacement(&os_str_to_string(part)))
                                        }
                                        _ => None,
                                    })
                                    .collect()
                            },
                        )
                    })
                    .iter()
                    .any(|part| part.contains(normalized))
            })
        };

        included && !excluded && included_any
    }

    /// Get all files that need to be renamed.
    fn gather_files_to_rename(&mut self) -> Result<Vec<(PathBuf, PathBuf)>> {
        // Handle recursive prefix/suffix separately - they compute per-file
        if self.config.prefix_dir_recursive || self.config.suffix_dir_recursive {
            return Ok(self.gather_files_with_recursive_prefix_suffix());
        }

        // Non-recursive prefix/suffix: use root directory name for all files
        if self.config.prefix_dir || self.config.suffix_dir {
            self.configure_prefix_suffix_from_directory()?;
        }

        if self.root.is_file() || fs::symlink_metadata(&self.root).is_ok_and(|meta| meta.file_type().is_symlink()) {
            if !self.matches_filters(&self.root) {
                return Ok(Vec::new());
            }
            if self.config.verbose {
                println!("{}", format!("Formatting file {}", self.root.display()).bold());
            }
            return Ok(self
                .formatted_filepath(&self.root)
                .ok()
                .filter(|new_path| Self::path_changed(&self.root, new_path))
                .map_or_default(|new_path| vec![(self.root.clone(), new_path)]));
        }

        if self.config.verbose {
            println!("{}", format!("Formatting files under {}", self.root.display()).bold());
        }

        let max_depth = if self.config.recurse { 100 } else { 1 };

        // Collect all file paths first
        let paths: Vec<PathBuf> = WalkDir::new(&self.root)
            .max_depth(max_depth)
            .into_iter()
            .filter_entry(|entry| !cli_tools_common::should_skip_entry(entry))
            .filter_map(Result::ok)
            .map(walkdir::DirEntry::into_path)
            .collect();

        let progress_bar = Self::create_progress_bar(paths.len() as u64);

        // Filter and format files in parallel
        let mut results: Vec<_> = paths
            .into_par_iter()
            .filter_map(|path| {
                let result = if self.matches_filters(&path) {
                    self.formatted_filepath(&path)
                        .ok()
                        .filter(|new_path| Self::path_changed(&path, new_path))
                        .map(|new_path| (path, new_path))
                } else {
                    None
                };
                progress_bar.inc(1);
                result
            })
            .collect();

        progress_bar.finish_and_clear();

        // Sort sequentially after parallel collection
        results.sort_by_cached_key(|(path, _)| cli_tools_common::path_to_string(path).to_lowercase());

        Ok(results)
    }

    /// Get all files to rename using recursive prefix/suffix mode.
    /// Each file in a subdirectory uses its immediate parent directory name as the prefix/suffix.
    /// Files directly in the input directory are skipped.
    fn gather_files_with_recursive_prefix_suffix(&self) -> Vec<(PathBuf, PathBuf)> {
        if self.config.verbose {
            println!(
                "{}",
                format!(
                    "Formatting files under {} with recursive parent prefix/suffix",
                    self.root.display()
                )
                .bold()
            );
        }

        let max_depth = if self.config.recurse { 100 } else { 1 };

        // Start at depth 2 so files directly in the input directory are skipped,
        // since their immediate parent is the input directory itself rather than a subdirectory.
        let paths: Vec<PathBuf> = WalkDir::new(&self.root)
            .min_depth(2)
            .max_depth(max_depth)
            .into_iter()
            .filter_entry(|entry| !cli_tools_common::should_skip_entry(entry))
            .filter_map(Result::ok)
            .map(walkdir::DirEntry::into_path)
            .filter(|path| path.is_file())
            .collect();

        let progress_bar = Self::create_progress_bar(paths.len() as u64);

        // Process files - cannot use parallel iteration since we need to modify prefix/suffix per file
        let mut results: Vec<(PathBuf, PathBuf)> = Vec::new();

        for path in paths {
            if self.matches_filters(&path)
                && let Some(result) = self.format_file_with_parent_prefix_suffix(&path)
                && Self::path_changed(&path, &result)
            {
                results.push((path, result));
            }
            progress_bar.inc(1);
        }

        progress_bar.finish_and_clear();

        // Sort results
        results.sort_by_cached_key(|(path, _)| cli_tools_common::path_to_string(path).to_lowercase());

        results
    }

    /// Get all directories that need to be renamed.
    fn gather_directories_to_rename(&self, path_specified: bool) -> Vec<(PathBuf, PathBuf)> {
        // Path specified without recurse - rename only that specific directory
        if path_specified && !self.config.recurse {
            return self
                .formatted_directory_path(&self.root)
                .ok()
                .filter(|new_path| Self::path_changed(&self.root, new_path))
                .map(|new_path| (self.root.clone(), new_path))
                .into_iter()
                .collect();
        }

        // No path specified, or recursing - rename directories inside root, not root itself
        let walker = if self.config.recurse {
            WalkDir::new(&self.root).min_depth(1)
        } else {
            WalkDir::new(&self.root).min_depth(1).max_depth(1)
        };

        // Collect all directory paths first
        let paths: Vec<PathBuf> = walker
            .into_iter()
            .filter_entry(|entry| !cli_tools_common::should_skip_entry(entry))
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .map(walkdir::DirEntry::into_path)
            .collect();

        let progress_bar = Self::create_progress_bar(paths.len() as u64);

        let mut results: Vec<_> = paths
            .into_par_iter()
            .filter_map(|path| {
                let result = if self.matches_filters(&path) {
                    self.formatted_directory_path(&path)
                        .ok()
                        .filter(|new_path| Self::path_changed(&path, new_path))
                        .map(|new_path| (path, new_path))
                } else {
                    None
                };
                progress_bar.inc(1);
                result
            })
            .collect();

        progress_bar.finish_and_clear();

        // Sort by depth to rename children before parents, avoiding renaming conflicts
        results.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));

        results
    }

    /// Move all non-directory entries recursively from source directory to target directory,
    /// skipping targets already reserved earlier in the batch.
    fn move_directory_contents(
        &self,
        source_dir: &Path,
        target_dir: &Path,
        reservations: &mut TargetReservations,
    ) -> Result<bool> {
        let mut any_entries_moved = false;
        let policy = if self.config.overwrite {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::Skip
        };

        for entry in WalkDir::new(source_dir)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|entry| !entry.file_type().is_dir())
        {
            let source_entry = entry.path();
            let relative_path = source_entry.strip_prefix(source_dir)?;
            let target_entry = target_dir.join(relative_path);
            cli_tools_common::check_destination_parents(target_dir, &target_entry)?;

            if reservations.contains(&target_entry) {
                println!(
                    "{}",
                    format!("Skipping reserved file: {}", target_entry.display()).yellow()
                );
                continue;
            }

            // Create parent directories if they do not exist.
            if let Some(parent) = target_entry.parent() {
                fs::create_dir_all(parent)?;
            }

            let existed = fs::symlink_metadata(&target_entry).is_ok();
            match cli_tools_common::safe_rename(source_entry, &target_entry, policy)? {
                RenameOutcome::SkippedExisting => {
                    println!(
                        "{}",
                        format!("Skipping existing file: {}", target_entry.display()).yellow()
                    );
                }
                RenameOutcome::Renamed | RenameOutcome::CaseRenamed => {
                    if self.config.verbose {
                        if existed {
                            println!("Overwriting existing file: {}", target_entry.display());
                        } else {
                            println!("Moving file: {}", target_entry.display());
                        }
                    }
                    reservations.reserve(&target_entry);
                    self.record_change(PathChange::moved_file(source_entry, &target_entry));
                    any_entries_moved = true;
                }
                RenameOutcome::Unchanged => {}
            }
        }

        Ok(any_entries_moved)
    }

    /// Remove empty directories recursively from the bottom up
    fn remove_empty_directories(&self, dir: &Path) -> Result<()> {
        for entry in WalkDir::new(dir)
            .into_iter()
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.file_type().is_dir())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        // Process from deepest to shallowest
        {
            let dir_path = entry.path();
            if dir_path != dir && cli_tools_common::is_directory_empty(dir_path) {
                if self.config.verbose {
                    println!("Removing empty directory: {}", dir_path.display());
                }
                fs::remove_dir(dir_path)?;
                self.record_change(PathChange::removed_directory(dir_path));
            }
        }

        // Finally, try to remove the source directory itself
        if cli_tools_common::is_directory_empty(dir) {
            if self.config.verbose {
                println!("Removing empty source directory: {}", dir.display());
            }
            fs::remove_dir(dir)?;
            self.record_change(PathChange::removed_directory(dir));
        }

        Ok(())
    }

    /// Rename all given path pairs or just print changes if dryrun is enabled.
    fn rename_paths(&self, paths: &[(PathBuf, PathBuf)]) -> RenameBatchCounts {
        let mut counts = RenameBatchCounts::default();
        let max_items = paths.len();
        let max_chars = paths
            .len()
            .checked_ilog10()
            .map_or(1, |magnitude| magnitude as usize + 1);
        // Track destinations claimed earlier in this batch so --force never overwrites
        // another renamed source and dry-run reports the same collision outcomes as a real run.
        let mut reservations = TargetReservations::new();
        let pending_sources = Self::index_sources(paths);

        for (index, (path, target)) in paths.iter().enumerate() {
            let mut new_path = target.as_path();
            let old_str = cli_tools_common::get_relative_path_or_filename(path, &self.root);
            let mut new_str = cli_tools_common::get_relative_path_or_filename(new_path, &self.root);
            let number = format!("{:>max_chars$} / {max_items}", index + 1);

            let disposition = self.classify_target(path, new_path, index, &pending_sources, &reservations);
            let is_directory_merge = matches!(disposition, RenameTarget::MergeDirectory);
            let mut skip_rename = false;
            let incremented_path;

            if matches!(disposition, RenameTarget::Conflict) {
                if self.config.increment_name {
                    match Self::get_incremented_path_avoiding(new_path, &reservations) {
                        Ok(incremented) => {
                            incremented_path = incremented;
                            new_path = &incremented_path;
                            new_str = cli_tools_common::get_relative_path_or_filename(new_path, &self.root);
                        }
                        Err(e) => {
                            eprintln!("{}", format!("Error while incrementing name: {e}").red());
                            counts.failed += 1;
                            continue;
                        }
                    }
                } else {
                    skip_rename = true;
                }
            }

            if !skip_rename && !is_directory_merge {
                reservations.reserve(new_path);
            }

            if self.config.dryrun {
                println!("{}", format!("Dryrun {number}:").bold().cyan());
                cli_tools_common::show_diff(&old_str, &new_str);

                // A dry run reports and counts the same skips a real run makes.
                if skip_rename {
                    println!(
                        "{}",
                        format!("Would skip rename to already existing file: {new_str}").yellow()
                    );
                    continue;
                }

                if is_directory_merge {
                    println!("Would merge directory: {old_str} -> {new_str}");
                }
                counts.renamed += 1;
                continue;
            }

            println!("{}", format!("Rename {number}:").bold().magenta());
            cli_tools_common::show_diff(&old_str, &new_str);

            if is_directory_merge {
                if self.config.verbose {
                    println!("Merging directory: {old_str} -> {new_str}");
                }

                match self.move_directory_contents(path, new_path, &mut reservations) {
                    Ok(_files_moved) => {
                        // Try to remove the source directory and any empty parent directories
                        if let Err(e) = self.remove_empty_directories(path) {
                            eprintln!("{}", format!("Could not remove empty directories: {e}").red());
                        }
                        counts.renamed += 1;
                    }
                    Err(e) => {
                        eprintln!("{}", format!("Error merging directories: {old_str}\n{e}").red());
                        counts.failed += 1;
                    }
                }
                continue;
            }

            if skip_rename {
                println!(
                    "{}",
                    format!("Skipping rename to already existing file: {new_str}").yellow()
                );
                continue;
            }

            match self.rename_path(path, new_path, &old_str, &new_str) {
                SingleRenameOutcome::Renamed => counts.renamed += 1,
                SingleRenameOutcome::Skipped => {}
                SingleRenameOutcome::Failed => counts.failed += 1,
            }
        }
        counts
    }

    /// Rename one path, record the change, and report whether it succeeded, was skipped, or failed.
    ///
    /// An existing target is replaced only with the overwrite option and skipped otherwise.
    fn rename_path(&self, path: &Path, new_path: &Path, old_str: &str, new_str: &str) -> SingleRenameOutcome {
        let policy = if self.config.overwrite {
            OverwritePolicy::Overwrite
        } else {
            OverwritePolicy::Skip
        };
        match cli_tools_common::safe_rename(path, new_path, policy) {
            Ok(RenameOutcome::SkippedExisting) => {
                println!(
                    "{}",
                    format!("Skipping rename to already existing file: {new_str}").yellow()
                );
                SingleRenameOutcome::Skipped
            }
            Ok(outcome) => {
                if matches!(outcome, RenameOutcome::Renamed | RenameOutcome::CaseRenamed) {
                    let is_real_directory = fs::symlink_metadata(new_path).is_ok_and(|meta| meta.file_type().is_dir());
                    self.record_change(if is_real_directory {
                        PathChange::moved_directory(path, new_path)
                    } else {
                        PathChange::moved_file(path, new_path)
                    });
                }
                SingleRenameOutcome::Renamed
            }
            Err(e) => {
                eprintln!("{}", format!("Error renaming: {old_str}\n{e}").red());
                SingleRenameOutcome::Failed
            }
        }
    }

    /// Remember a completed change for [`Self::take_path_changes`].
    fn record_change(&self, change: PathChange) {
        if let Ok(mut changes) = self.path_changes.lock() {
            changes.push(change);
        }
    }

    /// Get the full path with formatted filename and extension.
    fn formatted_filepath(&self, path: &Path) -> Result<PathBuf> {
        let is_file_or_non_dir_symlink = path.is_file()
            || (!path.is_dir() && fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()));
        if !is_file_or_non_dir_symlink {
            anyhow::bail!("Path is not a file")
        }

        if let Ok((file_name, file_extension)) = get_normalized_file_name_and_extension(path) {
            let formatted_stem = self.format_name(&file_name);
            if formatted_stem.is_empty() {
                anyhow::bail!("Formatted filename stem is empty");
            }
            let normalized_extension = normalize_extension(&file_extension);
            let new_file = if normalized_extension.is_empty() {
                formatted_stem
            } else {
                format!("{formatted_stem}.{normalized_extension}")
            };
            let new_path = path.with_file_name(new_file);
            Ok(new_path)
        } else {
            Err(anyhow!("Failed to get filename"))
        }
    }

    /// Get the full path with formatted directory name.
    fn formatted_directory_path(&self, path: &Path) -> Result<PathBuf> {
        if !path.is_dir() {
            anyhow::bail!("Path is not a directory")
        }

        let directory_name = os_str_to_string(path.file_name().context("Failed to get directory name")?);
        let formatted_name = self.format_directory_name(&directory_name);
        if formatted_name.is_empty() {
            anyhow::bail!("Formatted directory name is empty");
        }

        Ok(path.with_file_name(formatted_name))
    }

    /// Configure prefix or suffix from the root directory name.
    ///
    /// Sets up the prefix/suffix value, deduplication patterns,
    /// and regex reordering rules based on the directory name.
    fn configure_prefix_suffix_from_directory(&mut self) -> Result<()> {
        let formatted_dir = if self.root.is_dir() {
            cli_tools_common::get_normalized_dir_name(&self.root)?
        } else {
            let parent_dir = self.root.parent().context("Failed to get parent dir")?;
            cli_tools_common::get_normalized_dir_name(parent_dir)?
        };
        let name = self.format_name(&formatted_dir);
        if self.config.prefix_dir && self.config.prefix.is_none() {
            if self.config.verbose {
                println!("Using directory prefix: {name}");
            }
            // Only add reordering regexes if prefix_dir_start is not set
            if !self.config.prefix_dir_start {
                let regexes = Self::build_prefix_dir_regexes(&name)?;
                self.config.regex_replace_after.extend(regexes);
            }
            // Add prefix to deduplication patterns to remove consecutive duplicates
            let prefix_with_dot = if name.ends_with('.') {
                name.clone()
            } else {
                format!("{name}.")
            };
            let already_exists = self
                .config
                .deduplicate_patterns
                .iter()
                .any(|(_, existing)| existing == &prefix_with_dot);
            if !already_exists {
                let escaped = regex::escape(&prefix_with_dot);
                if let Ok(re) = Regex::new(&format!(r"({escaped}){{2,}}")) {
                    self.config.deduplicate_patterns.push((re, prefix_with_dot));
                }
            }
            self.config.prefix = Some(name);
        } else if self.config.suffix_dir && self.config.suffix.is_none() {
            if self.config.verbose {
                println!("Using directory suffix: {name}");
            }
            self.config.suffix = Option::from(name);
        }
        Ok(())
    }

    /// Decide whether the destination is usable, mergeable, or needs a different path.
    fn classify_target(
        &self,
        source: &Path,
        target: &Path,
        index: usize,
        sources: &HashMap<String, Vec<(usize, &Path)>>,
        reservations: &TargetReservations,
    ) -> RenameTarget {
        // A destination claimed earlier in this batch is a conflict whether or not the rename already happened,
        // so a dry run, where nothing exists yet, classifies it the same way as a real run.
        if reservations.contains(target) {
            return RenameTarget::Conflict;
        }
        if let Ok(metadata) = fs::symlink_metadata(target)
            && !cli_tools_common::paths_refer_to_same_entry(source, target)
        {
            let is_pending_source = sources.get(&Self::source_lookup_key(target)).is_some_and(|candidates| {
                candidates.iter().any(|&(source_index, candidate)| {
                    source_index > index && cli_tools_common::paths_refer_to_same_entry(candidate, target)
                })
            });
            if is_pending_source {
                return RenameTarget::Conflict;
            }

            // Only merge real directories. A symlink could point outside the run.
            if metadata.is_dir() && fs::symlink_metadata(source).is_ok_and(|metadata| metadata.is_dir()) {
                return RenameTarget::MergeDirectory;
            }
            if !self.config.overwrite {
                return RenameTarget::Conflict;
            }
        }

        RenameTarget::Available
    }

    /// Build regex patterns for prefix directory date reordering.
    fn build_prefix_dir_regexes(name: &str) -> Result<[(Regex, String); 4]> {
        let escaped_name = regex::escape(name);

        let prefix_regex_start_full_date = Regex::new(&format!(
            "^({escaped_name}\\.)(.{{1,32}}?\\.)((20[0-9]{{2}})\\.(?:1[0-2]|0?[1-9])\\.(?:[12]\\d|3[01]|0?[1-9])\\.)",
        ))
        .context("Failed to compile prefix dir full date regex")?;

        let prefix_regex_start_year = Regex::new(&format!("^({escaped_name}\\.)(.{{1,32}}?\\.)((20[0-9]{{2}})\\.)"))
            .context("Failed to compile prefix dir year regex")?;

        let prefix_regex_middle_full_date = Regex::new(&format!(
            "^(.{{1,32}}?\\.)({escaped_name}\\.)((20[0-9]{{2}})\\.(?:1[0-2]|0?[1-9])\\.(?:[12]\\d|3[01]|0?[1-9])\\.)"
        ))
        .context("Failed to compile prefix dir middle full date regex")?;

        let prefix_regex_middle_year = Regex::new(&format!("^(.{{1,32}}?\\.)({escaped_name}\\.)((20[0-9]{{2}})\\.)"))
            .context("Failed to compile prefix dir middle year regex")?;

        Ok([
            (prefix_regex_start_full_date, "$2.$3.$1.".to_string()),
            (prefix_regex_start_year, "$2.$3.$1.".to_string()),
            (prefix_regex_middle_full_date, "$1.$3.$2.".to_string()),
            (prefix_regex_middle_year, "$1.$3.$2.".to_string()),
        ])
    }

    /// Compare paths as strings to detect changes on case-insensitive filesystems.
    ///
    /// `PathBuf` comparison is case-insensitive on some systems,
    /// which misses case-only and extension-only changes like `Photo.JPG` → `Photo.jpg`.
    fn path_changed(old: &Path, new: &Path) -> bool {
        match (old.to_str(), new.to_str()) {
            (Some(old_str), Some(new_str)) => old_str != new_str,
            _ => cli_tools_common::path_to_string(old) != cli_tools_common::path_to_string(new),
        }
    }

    /// Index source paths by possible aliases and retain their positions in the batch.
    fn index_sources(paths: &[(PathBuf, PathBuf)]) -> HashMap<String, Vec<(usize, &Path)>> {
        let mut sources = HashMap::<_, Vec<_>>::new();
        for (index, (path, _)) in paths.iter().enumerate() {
            sources
                .entry(Self::source_lookup_key(path))
                .or_default()
                .push((index, path.as_path()));
        }
        sources
    }

    /// Group possible aliases of a source by case and Unicode spelling.
    /// The caller must still confirm entry identity on disk.
    fn source_lookup_key(path: &Path) -> String {
        path.to_string_lossy().to_lowercase().nfc().collect()
    }

    #[cfg(test)]
    fn get_incremented_path(original: &Path) -> Result<PathBuf> {
        Self::get_incremented_path_avoiding(original, &TargetReservations::new())
    }

    /// Find the next available numbered path that neither exists on disk nor is reserved in this batch.
    fn get_incremented_path_avoiding(original: &Path, reservations: &TargetReservations) -> Result<PathBuf> {
        let mut index = 2;
        let parent = original.parent().unwrap_or_else(|| Path::new(""));
        let (name, extension) = cli_tools_common::get_normalized_file_name_and_extension(original)?;
        loop {
            let file_name = if extension.is_empty() {
                format!("{name}.{index}")
            } else {
                format!("{name}.{index}.{extension}")
            };
            let new_path = parent.join(file_name);
            if fs::symlink_metadata(&new_path).is_err() && !reservations.contains(&new_path) {
                return Ok(new_path);
            }
            index += 1;
        }
    }

    /// Create a progress bar that is hidden during tests.
    fn create_progress_bar(len: u64) -> ProgressBar {
        #[cfg(test)]
        {
            let _ = len;
            ProgressBar::hidden()
        }
        #[cfg(not(test))]
        {
            let progress_bar = ProgressBar::new(len);
            progress_bar.set_style(
                ProgressStyle::default_bar()
                    .template(PROGRESS_BAR_TEMPLATE)
                    .expect("Failed to set progress bar template")
                    .progress_chars(PROGRESS_BAR_CHARS),
            );
            progress_bar
        }
    }
}

impl fmt::Display for DotRename {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Root: {}", self.root.display())?;
        write!(f, "{}", self.config)
    }
}

impl PathFilters {
    /// Compile the include, exclude, and literal pre-filter patterns of `config` for the given root.
    fn new(root: &Path, config: &DotRenameConfig) -> Self {
        Self {
            root_is_dir: root.is_dir(),
            include: config.include.iter().map(|pattern| PathPattern::new(pattern)).collect(),
            exclude: config.exclude.iter().map(|pattern| PathPattern::new(pattern)).collect(),
            include_any: config
                .include_any
                .iter()
                .map(|pattern| IncludeAnyPattern {
                    raw: pattern.clone(),
                    normalized: DotFormat::normalize_literal_pattern(pattern, config.convert_case),
                })
                .collect(),
        }
    }
}

impl PathPattern {
    /// Compile one pattern, trimming surrounding whitespace.
    ///
    /// A pattern with glob metacharacters is a glob, and any other non-blank pattern is a substring.
    fn new(pattern: &str) -> Self {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            Self::MatchAll
        } else if trimmed.contains(['*', '?', '[', '{']) {
            cli_tools_common::NameFilter::new(&[trimmed.to_string()], &[]).map_or(Self::InvalidGlob, Self::Glob)
        } else {
            Self::Substring(trimmed.to_lowercase())
        }
    }
}

#[cfg(test)]
mod test_prefix_suffix_options {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;

    /// Helper to create a test file with given name.
    fn create_test_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        File::create(&path).expect("Failed to create test file");
        path
    }

    /// Helper to create a subdirectory.
    fn create_subdir(parent: &Path, name: &str) -> PathBuf {
        let path = parent.join(name);
        fs::create_dir_all(&path).expect("Failed to create subdirectory");
        path
    }

    #[test]
    fn test_prefix_with_explicit_name() {
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("My.Prefix".to_string()),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        assert_eq!(dots.format_name("some file name"), "My.Prefix.Some.File.Name");
        assert_eq!(dots.format_name("another_file"), "My.Prefix.Another.File");
    }

    #[test]
    fn test_suffix_with_explicit_name() {
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                suffix: Some("My.Suffix".to_string()),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        assert_eq!(dots.format_name("some file name"), "Some.File.Name.My.Suffix");
        assert_eq!(dots.format_name("another_file"), "Another.File.My.Suffix");
    }

    #[test]
    fn gather_files_skips_serato_directory() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Music Library");
        let serato = create_subdir(&root, "_Serato_");
        let skipped_file = create_test_file(&serato, "skip me.txt");
        let normal_file = create_test_file(&root, "rename me.txt");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix: Some("Test".to_string()),
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");

        assert!(files.iter().any(|(path, _)| path == &normal_file));
        assert!(!files.iter().any(|(path, _)| path == &skipped_file));
    }

    #[test]
    fn test_prefix_dir_uses_root_directory_name() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Test Directory");
        create_test_file(&root, "some_file.txt");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        assert!(
            new_name.starts_with("Test.Directory."),
            "Expected prefix 'Test.Directory.', got: {new_name}"
        );
    }

    #[test]
    fn test_suffix_dir_uses_root_directory_name() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Test Directory");
        create_test_file(&root, "some_file.txt");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                suffix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        assert!(
            new_name.contains(".Test.Directory."),
            "Expected suffix 'Test.Directory', got: {new_name}"
        );
    }

    #[test]
    fn test_prefix_dir_recursive_uses_parent_directory_names() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root Dir");
        let sub1 = create_subdir(&root, "Sub One");
        let sub2 = create_subdir(&root, "Sub Two");

        create_test_file(&sub1, "file_in_sub1.txt");
        create_test_file(&sub2, "file_in_sub2.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 2);

        // Check that each file uses its parent directory name as prefix
        for (old_path, new_path) in &files {
            let parent_name = old_path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replace(' ', ".");

            let new_name = new_path.file_name().unwrap().to_string_lossy();
            assert!(
                new_name.starts_with(&parent_name),
                "File in '{}' should have prefix '{}', got: {}",
                old_path.parent().unwrap().display(),
                parent_name,
                new_name
            );
        }
    }

    #[test]
    fn test_suffix_dir_recursive_uses_parent_directory_names() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root Dir");
        let sub1 = create_subdir(&root, "Sub One");
        let sub2 = create_subdir(&root, "Sub Two");

        create_test_file(&sub1, "file_in_sub1.txt");
        create_test_file(&sub2, "file_in_sub2.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                suffix_dir: true,
                suffix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 2);

        // Check that each file uses its parent directory name as suffix
        for (old_path, new_path) in &files {
            let parent_name = old_path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .replace(' ', ".");

            let new_name = new_path.file_stem().unwrap().to_string_lossy();
            assert!(
                new_name.ends_with(&parent_name),
                "File in '{}' should have suffix '{}', got: {}",
                old_path.parent().unwrap().display(),
                parent_name,
                new_name
            );
        }
    }

    #[test]
    fn test_prefix_dir_start_prevents_date_reordering() {
        let dots_without_start = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Artist".to_string()),
                regex_replace_after: DotRename::build_prefix_dir_regexes("Artist").unwrap().to_vec(),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let dots_with_start = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Artist".to_string()),
                prefix_dir_start: true,
                // No regex_replace_after when prefix_dir_start is true
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // Without --start, date causes reordering (prefix moves after date)
        // The regex requires: prefix.content.year. (with trailing content after year)
        assert_eq!(
            dots_without_start.format_name("song title 2024 extra"),
            "Song.Title.2024.Artist.Extra"
        );

        // With --start, prefix stays at start
        assert_eq!(
            dots_with_start.format_name("song title 2024 extra"),
            "Artist.Song.Title.2024.Extra"
        );
    }

    #[test]
    fn test_prefix_recursive_different_subdirs_get_different_prefixes() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Music");
        let artist1 = create_subdir(&root, "Artist One");
        let artist2 = create_subdir(&root, "Artist Two");

        create_test_file(&artist1, "song1.mp3");
        create_test_file(&artist1, "song2.mp3");
        create_test_file(&artist2, "track1.mp3");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 3);

        let artist1_files: Vec<_> = files
            .iter()
            .filter(|(old, _)| old.parent().unwrap().ends_with("Artist One"))
            .collect();
        let artist2_files: Vec<_> = files
            .iter()
            .filter(|(old, _)| old.parent().unwrap().ends_with("Artist Two"))
            .collect();

        assert_eq!(artist1_files.len(), 2);
        assert_eq!(artist2_files.len(), 1);

        // Artist One files should have "Artist.One" prefix
        for (_, new_path) in artist1_files {
            let name = new_path.file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with("Artist.One."),
                "Expected 'Artist.One.' prefix, got: {name}"
            );
        }

        // Artist Two files should have "Artist.Two" prefix
        for (_, new_path) in artist2_files {
            let name = new_path.file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with("Artist.Two."),
                "Expected 'Artist.Two.' prefix, got: {name}"
            );
        }
    }

    #[test]
    fn test_prefix_and_suffix_cannot_both_be_set() {
        // This is enforced by clap conflicts_with, but test the behavior if both were set
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Prefix".to_string()),
                suffix: Some("Suffix".to_string()),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // Both should be applied (prefix first, then suffix)
        let result = dots.format_name("file name");
        assert_eq!(result, "Prefix.File.Name.Suffix");
    }

    #[test]
    fn test_recursive_mode_skips_root_files_and_uses_subdir_names() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root");
        let sub = create_subdir(&root, "Subdir");

        // File directly in the input directory is left unchanged
        create_test_file(&root, "root_file.txt");
        // File in subdir should use "Subdir" as parent
        create_test_file(&sub, "sub_file.txt");

        let dots = DotRename {
            root: root.clone(),
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 1, "Only the subdir file should be renamed");

        let (old_sub, new_sub) = &files[0];
        assert_eq!(old_sub.parent().unwrap(), sub);
        assert!(
            new_sub.file_name().unwrap().to_string_lossy().starts_with("Subdir."),
            "Subdir file should have 'Subdir.' prefix"
        );
        assert!(
            files.iter().all(|(old, _)| old.parent().unwrap() != root),
            "Files directly in the input directory must not be renamed"
        );
    }

    #[test]
    fn test_prefix_dir_with_deeply_nested_directories() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root");
        let level1 = create_subdir(&root, "Level One");
        let level2 = create_subdir(&level1, "Level Two");
        let level3 = create_subdir(&level2, "Level Three");

        create_test_file(&level3, "deep_file.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        // Should use immediate parent "Level Three", not root
        assert!(
            new_name.starts_with("Level.Three."),
            "Expected 'Level.Three.' prefix for deeply nested file, got: {new_name}"
        );
    }

    #[test]
    fn test_prefix_dir_non_recursive_uses_root_for_all() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root Dir");
        let sub = create_subdir(&root, "Subdir");

        create_test_file(&root, "file1.txt");
        create_test_file(&sub, "file2.txt");

        // Non-recursive prefix_dir should use root name for direct children only
        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                recurse: false,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        // Only root level file should be included (non-recursive)
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        assert!(
            new_name.starts_with("Root.Dir."),
            "Expected 'Root.Dir.' prefix, got: {new_name}"
        );
    }

    #[test]
    fn test_prefix_with_special_characters_in_directory_name() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Test (2024) [Special]");
        create_test_file(&root, "file.txt");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        // Special characters should be normalized
        assert!(
            new_name.starts_with("Test.2024.Special."),
            "Expected normalized prefix, got: {new_name}"
        );
    }

    #[test]
    fn test_suffix_with_special_characters_in_directory_name() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Artist & Band");
        create_test_file(&root, "song.mp3");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                suffix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_stem().unwrap().to_string_lossy();
        assert!(
            new_name.ends_with("Artist.&.Band")
                || new_name.ends_with("Artist.Band")
                || new_name.ends_with("Artist.and.Band"),
            "Expected normalized suffix, got: {new_name}"
        );
    }

    #[test]
    fn test_prefix_already_present_in_filename() {
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Artist.Name".to_string()),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // If filename already contains the prefix, it should not duplicate
        assert_eq!(dots.format_name("Artist Name - Song Title"), "Artist.Name.Song.Title");
        assert_eq!(dots.format_name("artist.name.song.title"), "Artist.Name.Song.Title");
    }

    #[test]
    fn test_suffix_already_present_in_filename() {
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                suffix: Some("2024".to_string()),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // If filename already ends with suffix, should not duplicate
        assert_eq!(dots.format_name("song title 2024"), "Song.Title.2024");
    }

    #[test]
    fn test_prefix_dir_with_numeric_directory_name() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "2024");
        create_test_file(&root, "file.txt");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 1);

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        assert!(
            new_name.starts_with("2024."),
            "Expected '2024.' prefix, got: {new_name}"
        );
    }

    #[test]
    fn test_prefix_dir_start_with_5_digit_filename() {
        let dots = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Prefix".to_string()),
                regex_replace_after: DotRename::build_prefix_dir_regexes("Prefix").unwrap().to_vec(),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // 5+ digit ID at start should keep prefix at start (skip reordering)
        assert_eq!(
            dots.format_name("12345 content 2024 extra"),
            "Prefix.12345.Content.2024.Extra"
        );

        // 4 digit number should allow reordering
        assert_eq!(
            dots.format_name("1234 content 2024 extra"),
            "1234.Content.2024.Prefix.Extra"
        );
    }

    #[test]
    fn test_prefix_recursive_with_include_filter() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root");
        let sub = create_subdir(&root, "Subdir");

        create_test_file(&sub, "include_this.txt");
        create_test_file(&sub, "exclude_this.txt");
        create_test_file(&sub, "include_sub.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                include: vec!["include".to_string()],
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 2, "Should only include files matching filter");

        for (old_path, _) in &files {
            let name = old_path.file_name().unwrap().to_string_lossy();
            assert!(
                name.contains("include"),
                "All files should match include filter, got: {name}"
            );
        }
    }

    #[test]
    fn test_prefix_recursive_with_exclude_filter() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root");
        let sub = create_subdir(&root, "Subdir");

        create_test_file(&sub, "keep_this.txt");
        create_test_file(&sub, "exclude_this.txt");
        create_test_file(&sub, "also_keep.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                exclude: vec!["exclude".to_string()],
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 2, "Should exclude files matching filter");

        for (old_path, _) in &files {
            let name = old_path.file_name().unwrap().to_string_lossy();
            assert!(
                !name.contains("exclude"),
                "No files should match exclude filter, got: {name}"
            );
        }
    }

    #[test]
    fn test_suffix_recursive_different_subdirs() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Videos");
        let cat1 = create_subdir(&root, "Category One");
        let cat2 = create_subdir(&root, "Category Two");

        create_test_file(&cat1, "video1.mp4");
        create_test_file(&cat2, "video2.mp4");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                suffix_dir: true,
                suffix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 2);

        let cat1_file = files
            .iter()
            .find(|(old, _)| old.parent().unwrap().ends_with("Category One"));
        let cat2_file = files
            .iter()
            .find(|(old, _)| old.parent().unwrap().ends_with("Category Two"));

        assert!(cat1_file.is_some());
        assert!(cat2_file.is_some());

        let (_, new_cat1) = cat1_file.unwrap();
        let (_, new_cat2) = cat2_file.unwrap();

        let name1 = new_cat1.file_stem().unwrap().to_string_lossy();
        let name2 = new_cat2.file_stem().unwrap().to_string_lossy();

        assert!(
            name1.ends_with("Category.One"),
            "Expected 'Category.One' suffix, got: {name1}"
        );
        assert!(
            name2.ends_with("Category.Two"),
            "Expected 'Category.Two' suffix, got: {name2}"
        );
    }

    #[test]
    fn test_prefix_with_date_reordering_full_date() {
        let dots_without_start = DotRename {
            root: PathBuf::default(),
            config: DotRenameConfig {
                prefix: Some("Show".to_string()),
                regex_replace_after: DotRename::build_prefix_dir_regexes("Show").unwrap().to_vec(),
                ..Default::default()
            },
            path_given: false,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        // Full date pattern: year.month.day
        assert_eq!(
            dots_without_start.format_name("episode title 2024.06.15 extra"),
            "Episode.Title.2024.06.15.Show.Extra"
        );
    }

    #[test]
    fn test_prefix_dir_empty_directory() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Empty Dir");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert!(files.is_empty(), "Empty directory should have no files to rename");
    }

    #[test]
    fn test_prefix_recursive_empty_subdirectories() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Root");
        let _empty_sub = create_subdir(&root, "Empty Sub");
        let has_files = create_subdir(&root, "Has Files");

        create_test_file(&has_files, "file.txt");

        let dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_with_recursive_prefix_suffix();
        assert_eq!(files.len(), 1, "Only files from non-empty dirs should be included");

        let (_, new_path) = &files[0];
        let new_name = new_path.file_name().unwrap().to_string_lossy();
        assert!(
            new_name.starts_with("Has.Files."),
            "Expected 'Has.Files.' prefix, got: {new_name}"
        );
    }

    #[test]
    fn test_multiple_files_same_directory_get_same_prefix() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Album Name");

        create_test_file(&root, "track01.mp3");
        create_test_file(&root, "track02.mp3");
        create_test_file(&root, "track03.mp3");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 3);

        // All files should have the same prefix
        for (_, new_path) in &files {
            let new_name = new_path.file_name().unwrap().to_string_lossy();
            assert!(
                new_name.starts_with("Album.Name."),
                "All files should have 'Album.Name.' prefix, got: {new_name}"
            );
        }
    }

    #[test]
    fn test_prefix_preserves_file_extension() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_subdir(temp_dir.path(), "Test");

        create_test_file(&root, "file.TXT");
        create_test_file(&root, "video.MP4");
        create_test_file(&root, "image.JPEG");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 3);

        for (_, new_path) in &files {
            let ext = new_path.extension().unwrap().to_string_lossy();
            // Extensions should be lowercased
            assert!(
                ext.chars().all(|c| c.is_lowercase() || c.is_numeric()),
                "Extension should be lowercase, got: {ext}"
            );
        }

        // JPEG should be normalized to jpg
        let jpeg_result = files.iter().find(|(old, _)| {
            old.file_name()
                .is_some_and(|name| name.to_string_lossy().contains("JPEG"))
        });
        assert!(jpeg_result.is_some(), "Should find JPEG file in results");
        let (_, jpeg_new_path) = jpeg_result.expect("JPEG file not found");
        assert_eq!(
            jpeg_new_path.extension().unwrap().to_string_lossy(),
            "jpg",
            "JPEG should be normalized to jpg"
        );
    }
}

#[cfg(test)]
mod test_extension_only_rename {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;

    fn create_test_dir(parent: &Path, name: &str) -> PathBuf {
        let path = parent.join(name);
        fs::create_dir_all(&path).expect("Failed to create test directory");
        path
    }

    fn create_test_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        File::create(&path).expect("Failed to create test file");
        path
    }

    #[test]
    fn jpeg_renamed_to_jpg_when_stem_unchanged() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_test_dir(temp_dir.path(), "TestDir");

        create_test_file(&root, "Semireal1.jpeg");
        create_test_file(&root, "Semireal2.jpeg");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig::default(),
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 2, "Both jpeg files should be detected for rename");

        for (old_path, new_path) in &files {
            assert_eq!(
                old_path.extension().unwrap().to_string_lossy(),
                "jpeg",
                "Original should have jpeg extension"
            );
            assert_eq!(
                new_path.extension().unwrap().to_string_lossy(),
                "jpg",
                "New path should have jpg extension"
            );
        }
    }

    #[test]
    fn uppercase_extension_renamed_when_stem_unchanged() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_test_dir(temp_dir.path(), "TestDir");

        create_test_file(&root, "Photo.JPG");
        create_test_file(&root, "Video.MP4");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig::default(),
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 2, "Both files with uppercase extensions should be renamed");

        for (_, new_path) in &files {
            let ext = new_path.extension().unwrap().to_string_lossy();
            assert!(
                ext.chars().all(|c| c.is_lowercase() || c.is_numeric()),
                "Extension should be lowercase, got: {ext}"
            );
        }
    }

    #[test]
    fn already_normalized_extension_skipped() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let root = create_test_dir(temp_dir.path(), "TestDir");

        create_test_file(&root, "Semireal1.jpg");
        create_test_file(&root, "Semireal2.png");

        let mut dots = DotRename {
            root,
            config: DotRenameConfig::default(),
            path_given: true,
            path_changes: Mutex::new(Vec::new()),
            path_filters: OnceLock::new(),
        };

        let files = dots.gather_files_to_rename().expect("Failed to gather files");
        assert_eq!(files.len(), 0, "Already normalized files should not be renamed");
    }
}

#[cfg(test)]
mod rename_test_helpers {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;

    /// Temporary directory with a visible name, so the walker does not skip it as hidden.
    pub fn temporary_directory() -> TempDir {
        tempfile::Builder::new()
            .prefix("dots_test")
            .tempdir()
            .expect("temporary directory should be created")
    }

    /// Create a file inside the directory, creating parent directories as needed.
    pub fn write(directory: &Path, relative: &str) -> PathBuf {
        let path = directory.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent directories should be created");
        }
        File::create(&path).expect("file should be created");
        path
    }

    /// Create a directory inside the directory.
    pub fn directory(parent: &Path, relative: &str) -> PathBuf {
        let path = parent.join(relative);
        fs::create_dir_all(&path).expect("directory should be created");
        path
    }

    /// Names of the entries directly inside the directory, sorted.
    pub fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .expect("directory should be readable")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Instance rooted at the directory with the given config.
    pub fn dots(root: &Path, config: DotRenameConfig, path_given: bool) -> DotRename {
        DotRename::new(root.to_path_buf(), config, path_given)
    }
}

#[cfg(test)]
mod test_run_files {
    use super::rename_test_helpers::*;
    use super::*;

    #[test]
    fn renames_the_files_of_the_root_directory() {
        let temporary = temporary_directory();
        write(temporary.path(), "some file name.txt");
        write(temporary.path(), "another_file.txt");

        dots(temporary.path(), DotRenameConfig::default(), false)
            .run()
            .expect("the run should succeed");

        assert_eq!(
            entries(temporary.path()),
            vec!["Another.File.txt", "Some.File.Name.txt"]
        );
    }

    #[test]
    fn dryrun_leaves_every_file_alone() {
        let temporary = temporary_directory();
        write(temporary.path(), "some file name.txt");

        dots(
            temporary.path(),
            DotRenameConfig {
                dryrun: true,
                verbose: true,
                debug: true,
                ..Default::default()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["some file name.txt"]);
    }

    #[test]
    fn a_directory_of_already_formatted_files_is_left_alone() {
        let temporary = temporary_directory();
        write(temporary.path(), "Already.Formatted.txt");

        dots(
            temporary.path(),
            DotRenameConfig {
                verbose: true,
                ..Default::default()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Already.Formatted.txt"]);
    }

    #[test]
    fn a_single_file_path_is_renamed_on_its_own() {
        let temporary = temporary_directory();
        let file = write(temporary.path(), "some file.txt");
        write(temporary.path(), "other file.txt");

        dots(
            &file,
            DotRenameConfig {
                verbose: true,
                ..Default::default()
            },
            true,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Some.File.txt", "other file.txt"]);
    }

    #[test]
    fn renaming_directories_with_a_file_as_input_is_an_error() {
        let temporary = temporary_directory();
        let file = write(temporary.path(), "some file.txt");

        let error = dots(
            &file,
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
            true,
        )
        .run()
        .expect_err("a file input should be rejected");

        assert!(error.to_string().contains("Cannot rename directories"));
    }

    #[test]
    fn recursing_renames_files_in_subdirectories() {
        let temporary = temporary_directory();
        let nested = directory(temporary.path(), "nested dir");
        write(&nested, "deep file.txt");

        dots(
            temporary.path(),
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(&nested), vec!["Deep.File.txt"]);
    }
}

#[cfg(test)]
mod test_run_directories {
    use super::rename_test_helpers::*;
    use super::*;

    fn config() -> DotRenameConfig {
        DotRenameConfig {
            rename_directories: true,
            ..Default::default()
        }
    }

    #[test]
    fn renames_the_directories_inside_the_root() {
        let temporary = temporary_directory();
        directory(temporary.path(), "some dir name");
        directory(temporary.path(), "another_dir");

        dots(temporary.path(), config(), false)
            .run()
            .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Another Dir", "Some Dir Name"]);
    }

    #[test]
    fn a_given_directory_renames_itself_rather_than_its_children() {
        let temporary = temporary_directory();
        let target = directory(temporary.path(), "some dir name");
        directory(&target, "inner dir");

        dots(&target, config(), true).run().expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Some Dir Name"]);
        assert_eq!(
            entries(&temporary.path().join("Some Dir Name")),
            vec!["inner dir"],
            "only the given directory should be renamed"
        );
    }

    #[test]
    fn recursing_renames_the_deepest_directories_first() {
        let temporary = temporary_directory();
        let outer = directory(temporary.path(), "outer dir");
        directory(&outer, "inner dir");

        dots(
            temporary.path(),
            DotRenameConfig {
                recurse: true,
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Outer Dir"]);
        assert_eq!(entries(&temporary.path().join("Outer Dir")), vec!["Inner Dir"]);
    }

    #[test]
    fn the_include_filter_limits_the_renamed_directories() {
        let temporary = temporary_directory();
        directory(temporary.path(), "keep this");
        directory(temporary.path(), "skip that");

        dots(
            temporary.path(),
            DotRenameConfig {
                include: vec!["keep".to_string()],
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Keep This", "skip that"]);
    }

    #[test]
    fn directory_mode_applies_exclude_and_include_any_without_include() {
        let temporary = temporary_directory();
        directory(temporary.path(), "match alpha");
        directory(temporary.path(), "match skip");
        directory(temporary.path(), "other dir");

        dots(
            temporary.path(),
            DotRenameConfig {
                include_any: vec!["match".to_string()],
                exclude: vec!["skip".to_string()],
                ..config()
            },
            false,
        )
        .run()
        .expect("run");

        assert_eq!(
            entries(temporary.path()),
            vec!["Match Alpha", "match skip", "other dir"]
        );
    }

    #[test]
    fn prefix_dir_reorders_dates_in_2026_and_later() {
        let temporary = temporary_directory();
        let show_dir = directory(temporary.path(), "Show");
        std::fs::write(show_dir.join("episode title 2026.06.15 extra.mp4"), b"video").expect("write");

        DotRename::new(
            show_dir.clone(),
            DotRenameConfig {
                prefix_dir: true,
                ..Default::default()
            },
            true,
        )
        .run()
        .expect("run");

        assert_eq!(entries(&show_dir), vec!["Episode.Title.2026.06.15.Show.Extra.mp4"]);
    }

    #[test]
    fn nothing_to_rename_reports_and_succeeds() {
        let temporary = temporary_directory();
        directory(temporary.path(), "Already Formatted");

        dots(
            temporary.path(),
            DotRenameConfig {
                verbose: true,
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Already Formatted"]);
    }
}

#[cfg(test)]
mod test_directory_merge {
    use super::rename_test_helpers::*;
    use super::*;

    fn config() -> DotRenameConfig {
        DotRenameConfig {
            rename_directories: true,
            ..Default::default()
        }
    }

    #[test]
    fn merging_into_an_existing_directory_moves_the_files_and_drops_the_source() {
        let temporary = temporary_directory();
        let source = directory(temporary.path(), "some_dir");
        write(&source, "file one.txt");
        write(&source, "nested/file two.txt");
        directory(temporary.path(), "Some Dir");

        dots(
            temporary.path(),
            DotRenameConfig {
                verbose: true,
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Some Dir"]);
        let target = temporary.path().join("Some Dir");
        assert!(target.join("file one.txt").is_file());
        assert!(target.join("nested").join("file two.txt").is_file());
        assert!(!source.exists(), "the emptied source directory should be removed");
    }

    #[test]
    fn a_conflicting_file_is_kept_unless_overwrite_is_set() {
        let temporary = temporary_directory();
        let source = directory(temporary.path(), "some_dir");
        std::fs::write(source.join("same.txt"), b"from source").expect("file should be written");
        let target = directory(temporary.path(), "Some Dir");
        std::fs::write(target.join("same.txt"), b"from target").expect("file should be written");

        dots(temporary.path(), config(), false)
            .run()
            .expect("the run should succeed");

        let content = std::fs::read_to_string(target.join("same.txt")).expect("the file should exist");
        assert_eq!(content, "from target", "the existing file should survive");
        assert!(
            source.join("same.txt").is_file(),
            "the source file should be left behind"
        );
    }

    #[test]
    fn overwrite_replaces_the_conflicting_file() {
        let temporary = temporary_directory();
        let source = directory(temporary.path(), "some_dir");
        std::fs::write(source.join("same.txt"), b"from source").expect("file should be written");
        let target = directory(temporary.path(), "Some Dir");
        std::fs::write(target.join("same.txt"), b"from target").expect("file should be written");

        dots(
            temporary.path(),
            DotRenameConfig {
                overwrite: true,
                verbose: true,
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        let content = std::fs::read_to_string(target.join("same.txt")).expect("the file should exist");
        assert_eq!(content, "from source", "the moved file should win");
        assert!(!source.exists(), "the emptied source directory should be removed");
    }

    #[test]
    fn a_directory_renamed_in_the_same_run_does_not_receive_a_merge() {
        let temporary = temporary_directory();
        write(&directory(temporary.path(), "a.b"), "one.txt");
        write(&directory(temporary.path(), "a_b"), "two.txt");

        dots(temporary.path(), config(), false)
            .run()
            .expect("the run should succeed");

        let directories = entries(temporary.path());
        assert_eq!(
            directories.len(),
            2,
            "two unrelated directories were merged: {directories:?}"
        );
        for name in directories {
            assert_eq!(entries(&temporary.path().join(name)).len(), 1);
        }
    }

    #[test]
    fn dryrun_reports_the_merge_without_moving_anything() {
        let temporary = temporary_directory();
        let source = directory(temporary.path(), "some_dir");
        write(&source, "file one.txt");
        directory(temporary.path(), "Some Dir");

        dots(
            temporary.path(),
            DotRenameConfig {
                dryrun: true,
                ..config()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert!(source.join("file one.txt").is_file(), "nothing should move in a dryrun");
        assert_eq!(entries(temporary.path()), vec!["Some Dir", "some_dir"]);
    }
}

#[cfg(test)]
mod test_rename_conflicts {
    use super::rename_test_helpers::*;
    use super::*;

    #[test]
    fn a_dryrun_counts_the_same_renames_as_a_real_run() {
        let temporary = temporary_directory();
        let source = temporary.path().join("some file.txt");
        let target = temporary.path().join("Some.File.txt");
        std::fs::write(&source, b"source").expect("file should be written");
        std::fs::write(&target, b"target").expect("file should be written");
        let paths = vec![(source, target)];

        let dryrun = dots(
            temporary.path(),
            DotRenameConfig {
                dryrun: true,
                ..Default::default()
            },
            false,
        )
        .rename_paths(&paths);
        let real = dots(temporary.path(), DotRenameConfig::default(), false).rename_paths(&paths);

        assert_eq!(real.renamed, 0, "the existing target should be skipped");
        assert_eq!(real.failed, 0);
        assert_eq!(dryrun, real);
    }

    #[test]
    fn an_existing_target_is_skipped_by_default() {
        let temporary = temporary_directory();
        std::fs::write(temporary.path().join("some file.txt"), b"source").expect("file should be written");
        std::fs::write(temporary.path().join("Some.File.txt"), b"target").expect("file should be written");

        dots(temporary.path(), DotRenameConfig::default(), false)
            .run()
            .expect("the run should succeed");

        let content = std::fs::read_to_string(temporary.path().join("Some.File.txt")).expect("the file should exist");
        assert_eq!(content, "target");
        assert!(temporary.path().join("some file.txt").is_file());
    }

    #[test]
    fn increment_name_renames_beside_the_existing_file() {
        let temporary = temporary_directory();
        write(temporary.path(), "some file.txt");
        write(temporary.path(), "Some.File.txt");

        dots(
            temporary.path(),
            DotRenameConfig {
                increment_name: true,
                ..Default::default()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        assert_eq!(
            entries(temporary.path()),
            vec!["Some.File.2.txt", "Some.File.txt"],
            "the incremented name should be used"
        );
    }

    #[test]
    fn overwrite_replaces_the_existing_file() {
        let temporary = temporary_directory();
        std::fs::write(temporary.path().join("some file.txt"), b"source").expect("file should be written");
        std::fs::write(temporary.path().join("Some.File.txt"), b"target").expect("file should be written");

        dots(
            temporary.path(),
            DotRenameConfig {
                overwrite: true,
                ..Default::default()
            },
            false,
        )
        .run()
        .expect("the run should succeed");

        let content = std::fs::read_to_string(temporary.path().join("Some.File.txt")).expect("the file should exist");
        assert_eq!(content, "source");
        assert_eq!(entries(temporary.path()), vec!["Some.File.txt"]);
    }

    #[test]
    fn a_different_file_differing_only_by_case_is_never_replaced() {
        let temporary = temporary_directory();
        if !cli_tools_common::directory_is_case_sensitive(temporary.path()).expect("case probe should work") {
            return;
        }
        std::fs::write(temporary.path().join("Photo.JPG"), b"UPPER").expect("file should be written");
        std::fs::write(temporary.path().join("Photo.jpg"), b"ORIGINAL").expect("file should be written");

        dots(temporary.path(), DotRenameConfig::default(), false)
            .run()
            .expect("the run should succeed");

        let original = std::fs::read_to_string(temporary.path().join("Photo.jpg")).expect("the file should exist");
        assert_eq!(original, "ORIGINAL");
        let upper = std::fs::read_to_string(temporary.path().join("Photo.JPG")).expect("the file should exist");
        assert_eq!(upper, "UPPER");
    }

    #[test]
    fn a_capitalization_only_change_is_applied() {
        let temporary = temporary_directory();
        std::fs::write(temporary.path().join("photo.JPG"), b"image").expect("file should be written");

        dots(temporary.path(), DotRenameConfig::default(), false)
            .run()
            .expect("the run should succeed");

        assert_eq!(entries(temporary.path()), vec!["Photo.jpg"]);
        let content = std::fs::read_to_string(temporary.path().join("Photo.jpg")).expect("the file should exist");
        assert_eq!(content, "image");
    }
}

#[cfg(test)]
mod test_get_incremented_path {
    use super::rename_test_helpers::*;
    use super::*;

    #[test]
    fn the_first_free_index_starts_at_two() {
        let temporary = temporary_directory();
        let taken = write(temporary.path(), "Name.txt");

        let incremented = DotRename::get_incremented_path(&taken).expect("a free path should be found");

        assert_eq!(incremented, temporary.path().join("Name.2.txt"));
    }

    #[test]
    fn taken_indexes_are_skipped() {
        let temporary = temporary_directory();
        let taken = write(temporary.path(), "Name.txt");
        write(temporary.path(), "Name.2.txt");
        write(temporary.path(), "Name.3.txt");

        let incremented = DotRename::get_incremented_path(&taken).expect("a free path should be found");

        assert_eq!(incremented, temporary.path().join("Name.4.txt"));
    }
}

#[cfg(test)]
mod test_nested_trees {
    use super::*;
    use cli_tools_common::test_support::TempTree;

    /// Tree with unformatted file names at four depths and a few already formatted ones.
    fn deep_tree() -> TempTree {
        let tree = TempTree::new();
        tree.file_with("top file.txt", "top");
        tree.file_with("level one/second file.txt", "second");
        tree.file_with("level one/level two/third file.txt", "third");
        tree.file_with("level one/level two/level three/fourth file.txt", "fourth");
        tree.file_with("level one/Already.Formatted.txt", "formatted");
        tree.dir("level one/empty dir");
        tree
    }

    /// Run dots on the root of the tree with the given config.
    fn run(tree: &TempTree, config: DotRenameConfig) {
        DotRename::new(tree.path().to_path_buf(), config, false)
            .run()
            .expect("the run should succeed");
    }

    #[test]
    fn recursing_renames_files_at_every_depth_and_keeps_directories() {
        let tree = deep_tree();

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.snapshot(),
            vec![
                "Top.File.txt: top",
                "level one/",
                "level one/Already.Formatted.txt: formatted",
                "level one/Second.File.txt: second",
                "level one/empty dir/",
                "level one/level two/",
                "level one/level two/Third.File.txt: third",
                "level one/level two/level three/",
                "level one/level two/level three/Fourth.File.txt: fourth",
            ]
        );
    }

    #[test]
    fn without_recursing_only_the_root_files_are_renamed() {
        let tree = deep_tree();

        run(&tree, DotRenameConfig::default());

        assert_eq!(
            tree.files(),
            vec![
                "Top.File.txt",
                "level one/Already.Formatted.txt",
                "level one/level two/level three/fourth file.txt",
                "level one/level two/third file.txt",
                "level one/second file.txt",
            ]
        );
    }

    #[test]
    fn dryrun_on_a_deep_tree_changes_nothing() {
        let tree = deep_tree();
        let before = tree.snapshot();

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                dryrun: true,
                ..Default::default()
            },
        );
        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                dryrun: true,
                rename_directories: true,
                ..Default::default()
            },
        );

        assert_eq!(tree.snapshot(), before);
    }

    #[test]
    fn a_second_recursive_run_changes_nothing() {
        let tree = deep_tree();
        let config = || DotRenameConfig {
            recurse: true,
            ..Default::default()
        };
        run(&tree, config());
        let after_first_run = tree.snapshot();

        run(&tree, config());

        assert_eq!(tree.snapshot(), after_first_run);
    }

    #[test]
    fn hidden_files_and_directories_are_skipped_at_every_depth() {
        let tree = TempTree::new();
        tree.file(".hidden file.txt");
        tree.file(".hidden dir/inner file.txt");
        tree.file("level one/.secret/deep file.txt");
        tree.file("level one/level two/.another hidden.txt");
        tree.file("level one/level two/visible file.txt");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.files(),
            vec![
                ".hidden dir/inner file.txt",
                ".hidden file.txt",
                "level one/.secret/deep file.txt",
                "level one/level two/.another hidden.txt",
                "level one/level two/Visible.File.txt",
            ]
        );
    }

    #[test]
    fn hidden_directories_are_not_renamed_when_renaming_directories() {
        let tree = TempTree::with_entries(&[".hidden dir/", "level one/.hidden inner/", "level one/visible dir/"]);

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                rename_directories: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.dirs(),
            vec![
                ".hidden dir",
                "Level One",
                "Level One/.hidden inner",
                "Level One/Visible Dir"
            ]
        );
    }

    #[test]
    fn names_that_format_to_the_same_target_in_one_directory_keep_both_files() {
        let tree = TempTree::new();
        tree.file_with("nested/dir/some file.txt", "first");
        tree.file_with("nested/dir/some_file.txt", "second");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        let files = tree.files();
        assert_eq!(files.len(), 2, "no file should be lost: {files:?}");
        assert!(tree.exists("nested/dir/Some.File.txt"));
        let mut contents: Vec<String> = files.iter().map(|file| tree.read(file)).collect();
        contents.sort();
        assert_eq!(contents, vec!["first", "second"]);
    }

    #[test]
    fn names_that_format_to_the_same_target_with_overwrite_keep_both_files() {
        let tree = TempTree::new();
        tree.file_with("nested/dir/some file.txt", "first");
        tree.file_with("nested/dir/some_file.txt", "second");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                overwrite: true,
                ..Default::default()
            },
        );

        let files = tree.files();
        assert_eq!(
            files.len(),
            2,
            "overwrite must never destroy another source renamed earlier in the same batch: {files:?}"
        );
        let mut contents: Vec<String> = files.iter().map(|file| tree.read(file)).collect();
        contents.sort();
        assert_eq!(contents, vec!["first", "second"]);
    }

    #[test]
    fn overwrite_skips_a_pending_source_destination() {
        let tree = TempTree::new();
        tree.file_with("nested/Alpha.txt", "first");
        tree.file_with("nested/Beta.txt", "second");
        let config = DotRenameConfig {
            overwrite: true,
            ..Default::default()
        };
        let paths = vec![
            (tree.join("nested/Alpha.txt"), tree.join("nested/Beta.txt")),
            (tree.join("nested/Beta.txt"), tree.join("nested/Gamma.txt")),
        ];
        let before = tree.snapshot();

        let dryrun = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                dryrun: true,
                overwrite: true,
                ..Default::default()
            },
            false,
        );
        let planned = dryrun.rename_paths(&paths);
        assert_eq!(tree.snapshot(), before);

        let dots = DotRename::new(tree.path().to_path_buf(), config, false);
        assert_eq!(dots.rename_paths(&paths).renamed, 1);
        assert_eq!(
            tree.snapshot(),
            ["nested/", "nested/Alpha.txt: first", "nested/Gamma.txt: second"]
        );
        assert_eq!(planned.renamed, 1);
    }

    #[test]
    fn overwrite_protects_an_alias_of_a_pending_source_but_allows_its_case_change() {
        let tree = TempTree::new();
        tree.file_with("nested/Alpha.txt", "first");
        tree.file_with("nested/beta.txt", "second");
        let alias = tree.join("nested/Beta.txt");
        if !alias.exists() {
            return;
        }

        let dots = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                overwrite: true,
                ..Default::default()
            },
            false,
        );
        assert_eq!(
            dots.rename_paths(&[
                (tree.join("nested/Alpha.txt"), alias.clone()),
                (tree.join("nested/beta.txt"), alias),
            ])
            .renamed,
            1
        );
        assert_eq!(
            tree.snapshot(),
            ["nested/", "nested/Alpha.txt: first", "nested/Beta.txt: second"]
        );
    }

    #[test]
    fn overwrite_increments_a_pending_source_destination_when_requested() {
        let tree = TempTree::new();
        tree.file_with("nested/Alpha.txt", "first");
        tree.file_with("nested/Beta.txt", "second");
        tree.file_with("nested/Beta.2.txt", "untouched");
        let dots = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                overwrite: true,
                increment_name: true,
                ..Default::default()
            },
            false,
        );

        assert_eq!(
            dots.rename_paths(&[
                (tree.join("nested/Alpha.txt"), tree.join("nested/Beta.txt")),
                (tree.join("nested/Beta.txt"), tree.join("nested/Gamma.txt")),
            ])
            .renamed,
            2
        );
        assert_eq!(
            tree.snapshot(),
            [
                "nested/",
                "nested/Beta.2.txt: untouched",
                "nested/Beta.3.txt: first",
                "nested/Gamma.txt: second"
            ]
        );
    }

    #[test]
    fn directories_do_not_merge_into_a_pending_source() {
        let tree = TempTree::new();
        tree.file_with("nested/Alpha/item.txt", "first");
        tree.file_with("nested/Beta/item.txt", "second");
        let dots = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                rename_directories: true,
                overwrite: true,
                ..Default::default()
            },
            false,
        );

        assert_eq!(
            dots.rename_paths(&[
                (tree.join("nested/Alpha"), tree.join("nested/Beta")),
                (tree.join("nested/Beta"), tree.join("nested/Gamma")),
            ])
            .renamed,
            1
        );
        assert_eq!(
            tree.snapshot(),
            [
                "nested/",
                "nested/Alpha/",
                "nested/Alpha/item.txt: first",
                "nested/Gamma/",
                "nested/Gamma/item.txt: second"
            ]
        );
    }

    #[test]
    fn punctuation_only_names_are_skipped_and_extensionless_files_omit_trailing_dot() {
        let tree = TempTree::new();
        tree.file_with("---/secret.txt", "secret");
        tree.file_with("!!!.txt", "punct");
        tree.file_with("my readme", "docs");

        run(
            &tree,
            DotRenameConfig {
                rename_directories: true,
                recurse: true,
                ..Default::default()
            },
        );
        assert!(
            tree.exists("---/secret.txt"),
            "punctuation-only directory must not flatten into parent: {:?}",
            tree.snapshot()
        );

        run(
            &tree,
            DotRenameConfig {
                recurse: false,
                ..Default::default()
            },
        );
        assert!(
            tree.exists("!!!.txt"),
            "punctuation-only file must not become a hidden dotfile"
        );
        assert!(
            tree.exists("My.Readme"),
            "extensionless file must not gain a trailing dot: {:?}",
            tree.snapshot()
        );
        // Windows strips trailing dots when resolving a path, so check the listed names instead of `exists`.
        assert!(
            !tree.files().iter().any(|name| name.ends_with('.')),
            "{:?}",
            tree.files()
        );
    }

    #[test]
    fn names_that_format_to_the_same_target_with_incrementing_get_numbered() {
        let tree = TempTree::new();
        tree.file_with("nested/dir/some file.txt", "first");
        tree.file_with("nested/dir/some_file.txt", "second");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                increment_name: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.files(),
            vec!["nested/dir/Some.File.2.txt", "nested/dir/Some.File.txt"]
        );
    }

    #[test]
    fn the_same_name_in_different_directories_is_renamed_in_each() {
        let tree = TempTree::new();
        tree.file_with("first dir/some file.txt", "first");
        tree.file_with("second dir/deeper/some file.txt", "second");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.snapshot(),
            vec![
                "first dir/",
                "first dir/Some.File.txt: first",
                "second dir/",
                "second dir/deeper/",
                "second dir/deeper/Some.File.txt: second",
            ]
        );
    }

    #[test]
    fn an_existing_target_is_kept_without_overwrite() {
        let tree = TempTree::new();
        tree.file_with("dir/Some.File.txt", "existing");
        tree.file_with("dir/some file.txt", "incoming");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        assert_eq!(
            tree.snapshot(),
            vec!["dir/", "dir/Some.File.txt: existing", "dir/some file.txt: incoming"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_are_renamed_without_losing_files() {
        let tree = TempTree::new();
        let Some(_) = tree.non_utf8_file("nested dir", "some file", "txt") else {
            return;
        };
        tree.file("nested dir/other file.txt");

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        let files = tree.files();
        assert_eq!(files.len(), 2, "no file should be lost: {files:?}");
        assert!(tree.exists("nested dir/Other.File.txt"));
    }
}

#[cfg(test)]
mod test_symlinks {
    use super::*;
    use cli_tools_common::test_support::TempTree;

    /// Tree with a walk root and a directory outside it that the root links to.
    ///
    /// Returns `None` when the process may not create symlinks.
    fn linked_tree() -> Option<TempTree> {
        let tree = TempTree::new();
        tree.file_with("outside/real dir/inner file.txt", "inner");
        tree.file_with("outside/real file.txt", "real");
        tree.file("root/sub dir/plain file.txt");
        tree.try_symlink("outside/real dir", "root/sub dir/linked dir")?;
        tree.try_symlink("outside/real file.txt", "root/sub dir/linked file.txt")?;
        Some(tree)
    }

    /// Run dots on the "root" directory of the tree.
    fn run(tree: &TempTree, config: DotRenameConfig) {
        DotRename::new(tree.join("root"), config, false)
            .run()
            .expect("the run should succeed");
    }

    #[test]
    fn link_targets_outside_the_root_are_never_renamed() {
        let Some(tree) = linked_tree() else {
            return;
        };

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                ..Default::default()
            },
        );

        assert_eq!(tree.read("outside/real file.txt"), "real");
        assert_eq!(tree.read("outside/real dir/inner file.txt"), "inner");
        assert!(tree.exists("root/sub dir/Plain.File.txt"));
        assert!(
            tree.join("root/sub dir/linked dir")
                .symlink_metadata()
                .expect("the directory link should remain")
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn directories_behind_a_link_are_not_walked() {
        let Some(tree) = linked_tree() else {
            return;
        };

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                rename_directories: true,
                ..Default::default()
            },
        );

        assert!(tree.exists("outside/real dir/inner file.txt"));
        assert_eq!(tree.dirs(), vec!["outside", "outside/real dir", "root", "root/Sub Dir"]);
    }

    #[test]
    fn a_linked_directory_is_not_merged_into_an_existing_directory() {
        let tree = TempTree::new();
        tree.file_with("outside/real/data.txt", "outside data");
        tree.file_with("root/Some Dir/existing.txt", "existing");
        if tree.try_symlink("outside/real", "root/some_dir").is_none() {
            return;
        }

        run(
            &tree,
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
        );

        assert_eq!(tree.read("outside/real/data.txt"), "outside data");
        assert!(!tree.exists("root/Some Dir/data.txt"));
        assert!(tree.exists("root/some_dir"));
    }

    #[test]
    fn overwrite_does_not_replace_an_existing_directory_with_a_linked_one() {
        let tree = TempTree::new();
        tree.file_with("outside/real/data.txt", "outside data");
        tree.file_with("root/Some Dir/existing.txt", "existing");
        if tree.try_symlink("outside/real", "root/some_dir").is_none() {
            return;
        }

        let result = DotRename::new(
            tree.join("root"),
            DotRenameConfig {
                rename_directories: true,
                overwrite: true,
                ..Default::default()
            },
            false,
        )
        .run();
        assert!(
            result.is_err(),
            "refusing to replace an existing directory must report failure"
        );

        assert_eq!(tree.read("outside/real/data.txt"), "outside data");
        assert_eq!(tree.read("root/Some Dir/existing.txt"), "existing");
    }

    #[test]
    fn a_real_directory_is_not_merged_into_a_destination_symlink() {
        let tree = TempTree::new();
        tree.dir("outside/real");
        tree.file_with("root/some_dir/a.txt", "local");
        if tree.try_symlink("outside/real", "root/Some Dir").is_none() {
            return;
        }

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                rename_directories: true,
                ..Default::default()
            },
        );

        assert!(
            !tree.exists("outside/real/a.txt"),
            "must not move files through a destination symlink outside root"
        );
        assert!(tree.exists("root/some_dir/a.txt"));
    }

    #[test]
    fn merge_refuses_intermediate_destination_symlink() {
        let tree = TempTree::new();
        tree.file_with("outside/real/deep/track.txt", "original");
        tree.file_with("root/some_dir/languages/deep/track.txt", "local");
        if tree.try_symlink("outside/real", "root/Some Dir/languages").is_none() {
            return;
        }
        let before = tree.snapshot();

        let result = DotRename::new(
            tree.join("root"),
            DotRenameConfig {
                rename_directories: true,
                overwrite: true,
                ..Default::default()
            },
            false,
        )
        .run();
        assert!(
            result.is_err(),
            "refusing a directory merge through a symlink must report failure"
        );

        assert_eq!(tree.snapshot(), before);
    }

    #[test]
    fn broken_symlink_inside_target_directory_is_kept_without_overwrite() {
        let tree = TempTree::new();
        tree.file_with("root/some_dir/item.txt", "new");
        tree.dir("root/Some Dir");
        if tree
            .try_symlink("outside/missing.txt", "root/Some Dir/item.txt")
            .is_none()
        {
            return;
        }

        run(
            &tree,
            DotRenameConfig {
                recurse: true,
                rename_directories: true,
                ..Default::default()
            },
        );

        assert!(
            tree.join("root/Some Dir/item.txt")
                .symlink_metadata()
                .expect("broken link")
                .file_type()
                .is_symlink()
        );
        assert!(tree.exists("root/some_dir/item.txt"));
    }
}

#[cfg(test)]
mod test_remove_empty_directories {
    use super::*;
    use cli_tools_common::test_support::TempTree;

    #[test]
    fn removes_nested_empty_directories_and_keeps_those_with_files() {
        let tree = TempTree::with_entries(&[
            "source/empty a/",
            "source/nested/empty b/",
            "source/nested/deeper/empty c/",
            "source/kept/file.txt",
            "source/nested/hidden keeper/.hidden",
        ]);

        DotRename::default()
            .remove_empty_directories(&tree.join("source"))
            .expect("removal should succeed");

        assert_eq!(
            tree.dirs(),
            vec!["source", "source/kept", "source/nested", "source/nested/hidden keeper"]
        );
        assert_eq!(
            tree.files(),
            vec!["source/kept/file.txt", "source/nested/hidden keeper/.hidden"]
        );
    }

    #[test]
    fn a_tree_of_only_empty_directories_is_removed_entirely() {
        let tree = TempTree::with_entries(&["source/a/b/c/", "source/d/", "other/"]);

        DotRename::default()
            .remove_empty_directories(&tree.join("source"))
            .expect("removal should succeed");

        assert_eq!(tree.dirs(), vec!["other"]);
    }

    #[test]
    fn a_directory_holding_only_a_symlink_is_kept() {
        let tree = TempTree::new();
        tree.file("target.txt");
        tree.dir("source/empty/");
        if tree.try_symlink("target.txt", "source/link holder/link").is_none() {
            return;
        }

        DotRename::default()
            .remove_empty_directories(&tree.join("source"))
            .expect("removal should succeed");

        assert_eq!(tree.dirs(), vec!["source", "source/link holder"]);
        assert!(tree.exists("target.txt"));
    }
}

#[cfg(test)]
mod test_path_changes {
    use super::rename_test_helpers::*;
    use super::*;

    #[test]
    fn renamed_files_are_reported_as_moves() {
        let temporary = temporary_directory();
        let original = write(temporary.path(), "some file name.txt");
        let mut instance = dots(temporary.path(), DotRenameConfig::default(), false);

        instance.run().expect("the run should succeed");

        assert_eq!(
            instance.take_path_changes(),
            vec![PathChange::moved_file(
                original,
                temporary.path().join("Some.File.Name.txt")
            )]
        );
        assert_eq!(instance.take_path_changes(), Vec::new(), "taking empties the list");
    }

    #[test]
    fn dryrun_reports_no_changes() {
        let temporary = temporary_directory();
        write(temporary.path(), "some file name.txt");
        let mut instance = dots(
            temporary.path(),
            DotRenameConfig {
                dryrun: true,
                ..Default::default()
            },
            false,
        );

        instance.run().expect("the run should succeed");

        assert_eq!(instance.take_path_changes(), Vec::new());
    }

    #[test]
    fn renamed_directories_are_reported_as_directory_moves() {
        let temporary = temporary_directory();
        let original = directory(temporary.path(), "some_dir");
        write(&original, "Already.Formatted.txt");
        let mut instance = dots(
            temporary.path(),
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
            false,
        );

        instance.run().expect("the run should succeed");

        assert_eq!(
            instance.take_path_changes(),
            vec![PathChange::moved_directory(original, temporary.path().join("Some Dir"))]
        );
    }

    #[test]
    fn merged_directories_report_each_moved_file_and_the_removed_source() {
        let temporary = temporary_directory();
        let source = directory(temporary.path(), "some_dir");
        let first = write(&source, "file one.txt");
        let second = write(&source, "nested/file two.txt");
        let target = directory(temporary.path(), "Some Dir");
        let mut instance = dots(
            temporary.path(),
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
            false,
        );

        instance.run().expect("the run should succeed");

        let changes = instance.take_path_changes();
        assert!(
            changes.contains(&PathChange::moved_file(first, target.join("file one.txt"))),
            "{changes:?}"
        );
        assert!(
            changes.contains(&PathChange::moved_file(
                second,
                target.join("nested").join("file two.txt")
            )),
            "{changes:?}"
        );
        assert!(
            changes.contains(&PathChange::removed_directory(source.clone())),
            "{changes:?}"
        );
        assert!(
            changes.contains(&PathChange::removed_directory(source.join("nested"))),
            "{changes:?}"
        );
        assert_eq!(changes.len(), 4, "{changes:?}");
    }
}

#[cfg(test)]
mod test_path_filters {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    /// Build a renamer over `root` with the given include, exclude, and include any patterns.
    fn renamer(root: PathBuf, include: &[&str], exclude: &[&str], include_any: &[&str]) -> DotRename {
        let to_strings = |patterns: &[&str]| patterns.iter().map(ToString::to_string).collect();
        DotRename::new(
            root,
            DotRenameConfig {
                include: to_strings(include),
                exclude: to_strings(exclude),
                include_any: to_strings(include_any),
                ..Default::default()
            },
            true,
        )
    }

    /// Tree with a root directory named so that its parent path contains "keep".
    fn sample_tree() -> TempTree {
        TempTree::with_entries(&[
            "Keep Parent/Root/movie.TXT",
            "Keep Parent/Root/Sub Keep/clip.mp4",
            "Keep Parent/Root/Other/clip.mp4",
            "Keep Parent/single.txt",
        ])
    }

    #[test]
    fn substring_matches_relative_path_below_a_directory_root() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root.clone(), &["keep"], &[], &[]);

        assert!(
            !filter.matches_filters(&root.join("movie.TXT")),
            "parent above the root is ignored"
        );
        assert!(
            filter.matches_filters(&root.join("Sub Keep/clip.mp4")),
            "nested subdirectory matches"
        );
        assert!(!filter.matches_filters(&root.join("Other/clip.mp4")));
    }

    #[test]
    fn substring_matches_full_path_for_a_single_file_root() {
        let tree = sample_tree();
        let file = tree.join("Keep Parent/single.txt");
        let filter = renamer(file.clone(), &["KEEP PARENT"], &[], &[]);

        assert!(filter.matches_filters(&file));
    }

    #[test]
    fn substring_matches_file_name_for_a_path_outside_the_root() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root, &["single"], &["parent"], &[]);

        assert!(filter.matches_filters(&tree.join("Keep Parent/single.txt")));
    }

    #[test]
    fn glob_matches_only_the_file_name_ignoring_case() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let extension_filter = renamer(root.clone(), &["*.txt"], &[], &[]);
        let directory_glob_filter = renamer(root.clone(), &["sub*"], &[], &[]);

        assert!(extension_filter.matches_filters(&root.join("movie.TXT")));
        assert!(!extension_filter.matches_filters(&root.join("Sub Keep/clip.mp4")));
        assert!(!directory_glob_filter.matches_filters(&root.join("Sub Keep/clip.mp4")));
    }

    #[test]
    fn glob_exclude_rejects_matching_file_names() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root.clone(), &[], &["*.MP4"], &[]);

        assert!(filter.matches_filters(&root.join("movie.TXT")));
        assert!(!filter.matches_filters(&root.join("Other/clip.mp4")));
    }

    #[test]
    fn blank_patterns_match_everything() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let include_blank = renamer(root.clone(), &["  "], &[], &[]);
        let exclude_blank = renamer(root.clone(), &[], &[" "], &[]);

        assert!(include_blank.matches_filters(&root.join("movie.TXT")));
        assert!(!exclude_blank.matches_filters(&root.join("movie.TXT")));
    }

    #[test]
    fn invalid_glob_never_matches() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let include_invalid = renamer(root.clone(), &["[movie"], &[], &[]);
        let exclude_invalid = renamer(root.clone(), &[], &["[movie"], &[]);

        assert!(!include_invalid.matches_filters(&root.join("movie.TXT")));
        assert!(exclude_invalid.matches_filters(&root.join("movie.TXT")));
    }

    #[test]
    fn substring_patterns_ignore_case_and_surrounding_whitespace() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root.clone(), &["  MOVIE "], &[" Sub KEEP"], &[]);

        assert!(filter.matches_filters(&root.join("movie.TXT")));
        assert!(!filter.matches_filters(&root.join("Sub Keep/movie.mp4")));
    }

    #[test]
    fn include_any_is_case_sensitive_on_name_or_relative_path() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root.clone(), &[], &[], &["Sub", "TXT"]);

        assert!(filter.matches_filters(&root.join("movie.TXT")));
        assert!(filter.matches_filters(&root.join("Sub Keep/clip.mp4")));
        assert!(!filter.matches_filters(&root.join("Other/clip.mp4")));
        assert!(!renamer(root.clone(), &[], &[], &["sub"]).matches_filters(&root.join("Sub Keep/clip.mp4")));
        assert!(!renamer(root.clone(), &[], &[], &["Keep Parent"]).matches_filters(&root.join("movie.TXT")));
    }

    #[test]
    fn all_three_filters_must_pass() {
        let tree = sample_tree();
        let root = tree.join("Keep Parent/Root");
        let filter = renamer(root.clone(), &["*.mp4"], &["other"], &["Keep"]);

        assert!(filter.matches_filters(&root.join("Sub Keep/clip.mp4")));
        assert!(!filter.matches_filters(&root.join("Other/clip.mp4")));
        assert!(!filter.matches_filters(&root.join("movie.TXT")));
    }
}

#[cfg(test)]
mod test_path_changed {
    use super::*;

    #[test]
    fn identical_paths_are_unchanged() {
        assert!(!DotRename::path_changed(
            Path::new("dir/Photo.jpg"),
            Path::new("dir/Photo.jpg")
        ));
    }

    #[test]
    fn case_and_extension_only_changes_are_detected() {
        assert!(DotRename::path_changed(
            Path::new("dir/Photo.JPG"),
            Path::new("dir/Photo.jpg")
        ));
        assert!(DotRename::path_changed(
            Path::new("dir/photo.jpg"),
            Path::new("dir/Photo.jpg")
        ));
    }

    #[test]
    fn non_ascii_changes_are_detected() {
        assert!(DotRename::path_changed(Path::new("dir/É.txt"), Path::new("dir/é.txt")));
        assert!(!DotRename::path_changed(Path::new("dir/Ü.txt"), Path::new("dir/Ü.txt")));
    }
}

#[cfg(test)]
mod test_batch_merge_and_filter_alignment {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn multiple_sources_merging_into_existing_dir_under_force_do_not_overwrite_each_other() {
        let tree = TempTree::new();
        tree.dir("Some Dir");
        tree.file_with("some-dir/shared.txt", "from dash");
        tree.file_with("some-dir/only_dash.txt", "dash");
        tree.file_with("some_dir/shared.txt", "from underscore");
        tree.file_with("some_dir/only_underscore.txt", "underscore");

        let mut renamer = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                rename_directories: true,
                overwrite: true,
                ..Default::default()
            },
            false,
        );
        renamer.run().expect("directory merge run should succeed");

        assert_eq!(fs::read_to_string(tree.join("Some Dir/only_dash.txt")).unwrap(), "dash");
        assert_eq!(
            fs::read_to_string(tree.join("Some Dir/only_underscore.txt")).unwrap(),
            "underscore"
        );

        let moved_shared = fs::read_to_string(tree.join("Some Dir/shared.txt")).unwrap();
        let dash_left = tree.join("some-dir/shared.txt");
        let underscore_left = tree.join("some_dir/shared.txt");
        let surviving_contents: Vec<String> = [dash_left, underscore_left]
            .into_iter()
            .filter(|path| path.is_file())
            .map(|path| fs::read_to_string(path).unwrap())
            .collect();

        assert_eq!(
            surviving_contents.len(),
            1,
            "the colliding file from the second source directory must survive instead of being overwritten"
        );
        assert_ne!(
            moved_shared, surviving_contents[0],
            "both source contents must be preserved across the target and surviving source"
        );
    }

    #[cfg(unix)]
    #[test]
    fn merging_directory_moves_symlinks_as_well_as_files() {
        let tree = TempTree::new();
        let external = tree.file_with("external.txt", "target");
        tree.dir("Some Dir");
        let source = tree.dir("some_dir");
        tree.file_with("some_dir/regular.txt", "regular");
        std::os::unix::fs::symlink(&external, source.join("linked.txt")).unwrap();

        let mut renamer = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
            false,
        );
        renamer.run().expect("directory merge run should succeed");

        let moved_link = tree.join("Some Dir/linked.txt");
        assert!(
            fs::symlink_metadata(&moved_link).is_ok_and(|meta| meta.file_type().is_symlink()),
            "symlink should be moved into the merged target directory"
        );
        assert_eq!(fs::read_link(&moved_link).unwrap(), external);
        assert!(!source.exists(), "emptied source directory should be removed");
    }

    #[test]
    fn include_any_matches_spaced_dotted_and_case_converted_patterns() {
        let spaced_tree = TempTree::new();
        spaced_tree.file_with("alpha some words.txt", "a");
        spaced_tree.file_with("beta.some.words.txt", "b");
        spaced_tree.file_with("unrelated file.txt", "u");

        DotRename::new(
            spaced_tree.path().to_path_buf(),
            DotRenameConfig {
                include_any: vec!["some words".to_string()],
                replace: vec![("some words".to_string(), String::new())],
                ..Default::default()
            },
            true,
        )
        .run()
        .unwrap();

        assert!(spaced_tree.exists("Alpha.txt"));
        assert!(spaced_tree.exists("Beta.txt"));
        assert!(spaced_tree.exists("unrelated file.txt"));

        let dotted_tree = TempTree::new();
        dotted_tree.file_with("alpha some words.txt", "a");
        dotted_tree.file_with("beta_some_words.txt", "b");
        dotted_tree.file_with("unrelated file.txt", "u");

        DotRename::new(
            dotted_tree.path().to_path_buf(),
            DotRenameConfig {
                include_any: vec!["some.words".to_string()],
                replace: vec![("some.words".to_string(), String::new())],
                ..Default::default()
            },
            true,
        )
        .run()
        .unwrap();

        assert!(dotted_tree.exists("Alpha.txt"));
        assert!(dotted_tree.exists("Beta.txt"));
        assert!(dotted_tree.exists("unrelated file.txt"));

        let case_tree = TempTree::new();
        case_tree.file_with("alpha_FOO_clip.txt", "a");
        case_tree.file_with("beta_foo_clip.txt", "b");
        case_tree.file_with("unrelated file.txt", "u");

        DotRename::new(
            case_tree.path().to_path_buf(),
            DotRenameConfig {
                convert_case: true,
                include_any: vec!["FOO".to_string()],
                replace: vec![("FOO".to_string(), String::new())],
                ..Default::default()
            },
            true,
        )
        .run()
        .unwrap();

        assert!(case_tree.exists("Alpha.Clip.txt"));
        assert!(case_tree.exists("Beta.Clip.txt"));
        assert!(case_tree.exists("unrelated file.txt"));
    }
}

#[cfg(test)]
mod test_rename_mutation_gaps {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use cli_tools_common::test_support::TempTree;

    #[test]
    fn single_file_root_does_not_match_include_any_against_parent_directory() {
        let tree = TempTree::new();
        tree.file_with("match_dir/unrelated_file.txt", "data");
        let file = tree.path().join("match_dir/unrelated_file.txt");

        let renamer = DotRename::new(
            file.clone(),
            DotRenameConfig {
                include_any: vec!["match_dir".to_string()],
                ..Default::default()
            },
            true,
        );
        assert!(!renamer.matches_filters(&file));

        // A dotless separator-only pattern has no normalized form, so single-file raw matching relies on filename.
        tree.file_with("space name.txt", "data");
        let spaced_file = tree.path().join("space name.txt");
        let space_renamer = DotRename::new(
            spaced_file.clone(),
            DotRenameConfig {
                include_any: vec![" ".to_string()],
                ..Default::default()
            },
            true,
        );
        assert!(space_renamer.matches_filters(&spaced_file));

        // Directory root matches a file via the normalized form of its parent subdirectory.
        tree.file_with("nested_dir/clip.txt", "data");
        let nested_file = tree.path().join("nested_dir/clip.txt");
        let dir_renamer = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                include_any: vec!["nested.dir".to_string()],
                ..Default::default()
            },
            true,
        );
        assert!(dir_renamer.matches_filters(&nested_file));
    }

    #[test]
    fn recursive_prefix_and_suffix_modes_each_gather_files_independently() {
        let prefix_tree = TempTree::new();
        prefix_tree.file_with("Album/track one.mp3", "a");
        let mut prefix_renamer = DotRename::new(
            prefix_tree.path().to_path_buf(),
            DotRenameConfig {
                prefix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            true,
        );
        let prefix_pairs = prefix_renamer.gather_files_to_rename().unwrap();
        assert_eq!(prefix_pairs.len(), 1);
        assert!(prefix_pairs[0].1.ends_with("Album.Track.One.mp3"));

        let suffix_tree = TempTree::new();
        suffix_tree.file_with("Album/track one.mp3", "a");
        let mut suffix_renamer = DotRename::new(
            suffix_tree.path().to_path_buf(),
            DotRenameConfig {
                suffix_dir_recursive: true,
                recurse: true,
                ..Default::default()
            },
            true,
        );
        let suffix_pairs = suffix_renamer.gather_files_to_rename().unwrap();
        assert_eq!(suffix_pairs.len(), 1);
        assert!(suffix_pairs[0].1.ends_with("Track.One.Album.mp3"));
    }

    #[test]
    fn directory_merge_increments_renamed_count() {
        let tree = TempTree::new();
        tree.file_with("my_dir/a.txt", "a");
        tree.file_with("My Dir/b.txt", "b");
        let source = tree.path().join("my_dir");
        let target = tree.path().join("My Dir");

        let renamer = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                rename_directories: true,
                ..Default::default()
            },
            true,
        );
        let counts = renamer.rename_paths(&[(source, target)]);
        assert_eq!(counts.renamed, 1);
        assert_eq!(counts.failed, 0);
    }

    #[test]
    fn configure_prefix_suffix_deduplicates_patterns_and_respects_explicit_suffix() {
        let tree = TempTree::new();
        let folder = tree.path().join("Studio");
        std::fs::create_dir(&folder).unwrap();

        let existing_regex = Regex::new(r"(Studio\.){2,}").unwrap();
        let mut prefix_renamer = DotRename::new(
            folder.clone(),
            DotRenameConfig {
                prefix_dir: true,
                deduplicate_patterns: vec![(existing_regex, "Studio.".to_string())],
                ..Default::default()
            },
            true,
        );
        prefix_renamer.configure_prefix_suffix_from_directory().unwrap();
        assert_eq!(prefix_renamer.config.deduplicate_patterns.len(), 1);
        assert_eq!(prefix_renamer.config.prefix.as_deref(), Some("Studio"));

        let mut suffix_renamer = DotRename::new(
            folder,
            DotRenameConfig {
                suffix_dir: true,
                suffix: Some("Explicit".to_string()),
                ..Default::default()
            },
            true,
        );
        suffix_renamer.configure_prefix_suffix_from_directory().unwrap();
        assert_eq!(suffix_renamer.config.suffix.as_deref(), Some("Explicit"));
    }

    #[test]
    fn classify_target_ignores_earlier_entries_and_distinct_same_key_candidates() {
        let tree = TempTree::new();
        tree.file_with("source.txt", "src");
        tree.file_with("target.txt", "tgt");
        tree.file_with("other.txt", "other");
        let source = tree.path().join("source.txt");
        let target = tree.path().join("target.txt");
        let other = tree.path().join("other.txt");

        let renamer = DotRename::new(
            tree.path().to_path_buf(),
            DotRenameConfig {
                overwrite: true,
                ..Default::default()
            },
            true,
        );

        // Candidate at index 0 refers to target, but index 0 < current index 1 so it is not pending.
        let mut earlier_sources = HashMap::new();
        earlier_sources.insert(
            DotRename::source_lookup_key(&target),
            vec![(0_usize, target.as_path()), (2_usize, other.as_path())],
        );
        let disposition = renamer.classify_target(&source, &target, 1, &earlier_sources, &TargetReservations::new());
        assert!(matches!(disposition, RenameTarget::Available));
    }

    #[test]
    fn source_lookup_key_folds_case_and_distinguishes_paths() {
        let upper = DotRename::source_lookup_key(Path::new("/Media/Clip.MP4"));
        let lower = DotRename::source_lookup_key(Path::new("/media/clip.mp4"));
        let other = DotRename::source_lookup_key(Path::new("/media/other.mp4"));
        assert_eq!(upper, lower);
        assert_ne!(upper, other);
    }

    #[test]
    fn display_includes_root_path_and_config() {
        let renamer = DotRename::new(PathBuf::from("/tmp/sample_root"), DotRenameConfig::default(), true);
        let rendered = format!("{renamer}");
        assert!(rendered.contains("Root: /tmp/sample_root"));
        assert!(rendered.contains("Config:"));
    }

    #[cfg(unix)]
    #[test]
    fn path_changed_compares_non_utf8_paths() {
        let first = Path::new(OsStr::from_bytes(b"dir/\xffa.txt"));
        let second = Path::new(OsStr::from_bytes(b"dir/\xffb.txt"));
        assert!(DotRename::path_changed(first, second));
        assert!(!DotRename::path_changed(first, first));
    }
}

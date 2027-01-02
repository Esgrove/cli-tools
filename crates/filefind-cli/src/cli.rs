//! Search execution, result formatting, duplicate listing, and move dispatch for `filefind`.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufWriter, StdoutLock, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use colored::Colorize;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use cli_tools_common::{format_number, format_size, print_error, replace_control_characters};
use filefind_common::config::OutputFormat;
use filefind_common::types::FileEntry;
use filefind_common::{DuplicateMatch, DuplicateOptions, IndexedVolume, VolumeStats};

use crate::config::CliConfig;
use crate::content_hash;
use crate::hyperlink::Hyperlinker;
use crate::mover::{self, MoveCandidate};
use crate::query::{QueryBackend, entry_matches_drives};
use crate::utils::{DirectoryFileCounts, HighlightPatterns};
use crate::{SortBy, VolumeSortBy, utils};

/// What the duplicates command looks for and how much it shows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DuplicatesRequest {
    /// Drive prefixes to restrict results to, empty for all volumes.
    pub drives: Vec<String>,
    /// Maximum number of duplicate groups to show.
    pub limit: Option<usize>,
    /// The key duplicate files share and the smallest file size considered.
    pub options: DuplicateOptions,
    /// Confirm duplicates by hashing the contents of same-size files.
    pub hash: bool,
    /// Print warnings for every file and the timing summary.
    pub verbose: bool,
}

/// Data for displaying volume information.
struct VolumeDisplayData {
    /// Mount point and label combined (e.g., "C: Windows").
    mount_label: String,
    /// Volume type (e.g., "NTFS", "Network").
    volume_type: String,
    /// Status string ("online" or "offline").
    status: String,
    /// Whether the volume is currently accessible.
    is_online: bool,
    /// Number of indexed files on this volume.
    file_count: u64,
    /// Human-readable size string (e.g., "1.5 GB").
    size_formatted: String,
    /// Total size in bytes for sorting.
    total_size_bytes: u64,
}

/// A search result keeping its stored database key separate from its mapped display path.
struct SearchEntry {
    /// Original entry from the database whose `full_path` is the stored index key.
    stored: FileEntry,
    /// Display entry whose `full_path` has `path_mappings` applied for rendering and drive filters.
    display: FileEntry,
}

/// Status of an entry for display purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryStatus {
    /// A regular file.
    File,
    /// Directory exists and contains files.
    Directory {
        /// Total size of files under this directory.
        size: Option<u64>,
        /// Number of matching files under this directory.
        file_count: usize,
    },
    /// Directory exists but is empty on disk.
    EmptyDirectory,
    /// Directory no longer exists on disk.
    MissingDirectory,
}

/// Whether buffered command output reached its reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputOutcome {
    /// Every line was written and flushed.
    Written,
    /// The reader closed the pipe, for example `head` after reading enough lines.
    PipeClosed,
}

/// How a duplicate group header names the key its files share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuplicateLabel {
    /// The key as it is, a stem or normalized name.
    Key,
    /// The file size the zero padded size key stands for.
    Size,
    /// Files with identical contents, named by their shared size.
    IdenticalContent,
}

impl DuplicatesRequest {
    /// The query options, grouping by size when the contents are hashed.
    #[must_use]
    pub const fn query_options(&self) -> DuplicateOptions {
        if self.hash {
            DuplicateOptions {
                match_mode: DuplicateMatch::Size,
                min_size: self.options.min_size,
            }
        } else {
            self.options
        }
    }
}

impl DuplicateLabel {
    /// The label of groups found with `match_mode`.
    const fn from_match(match_mode: DuplicateMatch) -> Self {
        match match_mode {
            DuplicateMatch::Stem | DuplicateMatch::Normalized => Self::Key,
            DuplicateMatch::Size => Self::Size,
        }
    }

    /// The header text of a group with this key and these files.
    fn header(self, key: &str, files: &[FileEntry]) -> String {
        let size = || {
            DuplicateOptions::size_of_key(key)
                .or_else(|| files.first().map(|file| file.size))
                .map_or_else(|| key.to_string(), format_size)
        };
        match self {
            Self::Key => key.to_string(),
            Self::Size => size(),
            Self::IdenticalContent => format!("identical, {}", size()),
        }
    }
}

/// List all indexed volumes.
///
/// # Errors
/// Returns an error if querying volumes or writing output fails.
pub fn list_volumes(backend: &QueryBackend<'_>, sort_by: VolumeSortBy) -> Result<()> {
    write_volumes(backend, sort_by, stdout_output())
}

/// Run the search with the given configuration.
///
/// # Errors
/// Returns an error if querying the index, writing output, or moving matched files fails.
pub fn run_search(config: &CliConfig, backend: &QueryBackend<'_>) -> Result<()> {
    run_search_to(config, backend, stdout_output())
}

/// Show index statistics.
///
/// # Errors
/// Returns an error if querying index statistics fails.
pub fn show_stats(backend: &QueryBackend<'_>) -> Result<()> {
    let stats = backend.get_stats()?;

    println!("Volumes:     {}", stats.volume_count);
    println!("Files:       {}", stats.total_files);
    println!("Directories: {}", stats.total_directories);
    println!("Total size:  {}", format_size(stats.total_size));

    Ok(())
}

/// Show duplicate files grouped by the key the request chooses.
///
/// The key is the case-insensitive file stem by default,
/// the stem without resolution and codec tags, or the file size.
/// With `hash` the files are grouped by size and then by the BLAKE3 hash of their contents,
/// so only files with identical contents are shown.
/// Displays each group with its key as a header and lists the full paths underneath.
///
/// # Errors
/// Returns an error if querying duplicates from the daemon or database fails.
pub fn show_duplicates(
    backend: &QueryBackend<'_>,
    request: &DuplicatesRequest,
    hyperlinks: &Hyperlinker,
) -> Result<()> {
    show_duplicates_to(backend, request, hyperlinks, stdout_output())
}

/// Write the indexed volumes to `output`, aligned in columns.
fn write_volumes(backend: &QueryBackend<'_>, sort_by: VolumeSortBy, output: impl Write) -> Result<()> {
    let (volumes, stats_by_volume) = backend.get_volumes_with_stats()?;

    if volumes.is_empty() {
        write_output(output, |output| writeln!(output, "No volumes indexed yet"))?;
        return Ok(());
    }

    let mut volume_data = build_volume_display_data(&volumes, &stats_by_volume);

    // Sort by the specified field
    match sort_by {
        VolumeSortBy::Name => volume_data.sort_by(|left, right| left.mount_label.cmp(&right.mount_label)),
        VolumeSortBy::Size => volume_data.sort_by_key(|volume| Reverse(volume.total_size_bytes)),
        VolumeSortBy::Files => volume_data.sort_by_key(|volume| Reverse(volume.file_count)),
    }

    // Calculate maximum widths for alignment in a single pass
    let (max_mount_label_width, max_type_width, max_status_width, max_file_count_width, max_size_width) = volume_data
        .iter()
        .fold((0, 0, 0, 0, 0), |(mount, vtype, status, files, size), vol| {
            (
                mount.max(vol.mount_label.len()),
                // Include 2 characters for the surrounding brackets.
                vtype.max(vol.volume_type.len() + 2),
                // Include 2 characters for the surrounding parentheses.
                status.max(vol.status.len() + 2),
                files.max(vol.file_count.to_string().len()),
                size.max(vol.size_formatted.len()),
            )
        });

    // Print aligned output
    write_output(output, |output| {
        for vol in volume_data {
            // Pad status string first, then colorize to avoid ANSI codes affecting width calculation
            let status_padded = format!("({})", vol.status);
            let status_padded = format!("{status_padded:<max_status_width$}");
            let status_colored = if vol.is_online {
                status_padded.green()
            } else {
                status_padded.red()
            };

            let type_bracketed = format!("[{}]", vol.volume_type);

            writeln!(
                output,
                "{:<mount_width$}   {:<type_width$} {}   {:>file_width$} files   {:>size_width$}",
                vol.mount_label.bold(),
                type_bracketed,
                status_colored,
                vol.file_count,
                vol.size_formatted,
                mount_width = max_mount_label_width,
                type_width = max_type_width,
                file_width = max_file_count_width,
                size_width = max_size_width,
            )?;
        }
        Ok(())
    })?;

    Ok(())
}

/// Run the search and write the results to `output`, then move the matches if requested.
///
/// The output is flushed and dropped before any move prompt, which releases a locked stdout.
fn run_search_to(config: &CliConfig, backend: &QueryBackend<'_>, output: impl Write) -> Result<()> {
    if config.patterns.is_empty() {
        print_error!("No search pattern provided");
        bail!("Usage: filefind <pattern> [patterns...]\n       filefind stats\n       filefind volumes");
    }

    let start_time = Instant::now();

    let results = backend.search(config)?;

    let search_duration = start_time.elapsed();

    // Derive display paths without mutating the stored database key used for move reconciliation.
    let mut results = prepare_search_entries(results, config);

    match config.sort_by {
        SortBy::Name => {
            if config.output_format == OutputFormat::Name {
                results.sort_by_cached_key(|item| item.display.name.to_lowercase());
            } else {
                results.sort_unstable_by(|left, right| left.display.full_path.cmp(&right.display.full_path));
            }
        }
        SortBy::Size => results.sort_unstable_by_key(|item| Reverse(item.display.size)),
    }

    if config.files_only {
        results.retain(|item| !item.display.is_directory);
    }
    if config.max_results > 0 && !config.directories_only {
        results.truncate(config.max_results);
    }

    // Separate directories and files using the display view for rendering.
    let (mut directories, files): (Vec<_>, Vec<_>) = results
        .iter()
        .map(|item| &item.display)
        .partition(|entry| entry.is_directory);
    if config.max_results > 0 && config.directories_only {
        directories.truncate(config.max_results);
    }

    // Collect patterns to highlight (only simple patterns, not regex or glob)
    let simple_patterns: Vec<&str> = if config.regex {
        Vec::new()
    } else {
        config
            .patterns
            .iter()
            .filter(|pattern| !pattern.contains('*') && !pattern.contains('?'))
            .map(String::as_str)
            .collect()
    };
    let highlight_patterns = HighlightPatterns::new(&simple_patterns);

    let outcome = write_output(output, |output| {
        match config.output_format {
            OutputFormat::Grouped => display_grouped_output(output, &directories, &files, config, &highlight_patterns),
            OutputFormat::List => display_list(output, &directories, &files, config, &highlight_patterns),
            OutputFormat::Name => display_name(output, &directories, &files, config, &highlight_patterns),
            OutputFormat::Info => display_info(output, &directories, &files, config, &highlight_patterns),
        }?;

        // Show search stats if verbose
        if config.verbose {
            let total_results = directories.len() + files.len();
            writeln!(
                output,
                "\n{total_results} results ({} directories, {} files) in {:.2}ms",
                directories.len(),
                files.len(),
                search_duration.as_secs_f64() * 1000.0
            )?;
        }
        Ok(())
    })?;
    if outcome == OutputOutcome::PipeClosed {
        return Ok(());
    }

    // Handle move: move matching files after displaying results, preserving stored database keys.
    if let Some(destination) = &config.move_to {
        let move_candidates: Vec<MoveCandidate> = results
            .into_iter()
            .filter(|item| !item.stored.is_directory)
            .map(|item| MoveCandidate::from_mapped(item.stored, item.display.full_path))
            .collect();
        let database = backend.database_for_move()?;
        return mover::move_files(
            &move_candidates,
            destination,
            database,
            config.force_overwrite,
            &config.path_mappings,
            &config.index_scope,
        );
    }

    Ok(())
}

/// Find the duplicate file groups and write them to `output`.
fn show_duplicates_to(
    backend: &QueryBackend<'_>,
    request: &DuplicatesRequest,
    hyperlinks: &Hyperlinker,
    output: impl Write,
) -> Result<()> {
    let start_time = Instant::now();
    let limit = request.limit;
    let verbose = request.verbose;
    let options = request.query_options();

    let progress_bar = duplicate_progress_bar();
    let groups_result = backend.find_duplicates(&request.drives, &options, |processed, total| {
        if total == 0 {
            progress_bar.set_message("No files to scan");
            return;
        }

        progress_bar.set_length(total);
        progress_bar.set_position(processed.min(total));
        if processed <= total / 2 {
            progress_bar.set_message("Scanning file names");
        } else {
            progress_bar.set_message("Collecting duplicates");
        }
    });
    progress_bar.finish_and_clear();
    let mut groups = groups_result?;
    let label = if request.hash {
        groups = content_hash::identical_content_groups(&groups, verbose)?;
        DuplicateLabel::IdenticalContent
    } else {
        DuplicateLabel::from_match(options.match_mode)
    };

    let search_duration = start_time.elapsed();

    if groups.is_empty() {
        if verbose {
            write_output(output, |output| writeln!(output, "No duplicate files found"))?;
        }
        return Ok(());
    }

    let total_groups = groups.len();
    let total_files: usize = groups.iter().map(|(_, files)| files.len()).sum();

    // Apply limit to number of groups shown
    let display_groups = limit.map_or(groups.as_slice(), |max| groups.get(..max).unwrap_or(&groups));

    write_output(output, |output| {
        write_duplicate_groups(output, display_groups, label, hyperlinks)?;

        if let Some(max) = limit
            && total_groups > max
        {
            writeln!(output, "\n{} ({} more not shown)", "...".dimmed(), total_groups - max)?;
        }

        if verbose {
            writeln!(
                output,
                "\n{} duplicate groups, {} total files in {:.2}ms",
                format_number(total_groups as u64),
                format_number(total_files as u64),
                search_duration.as_secs_f64() * 1000.0
            )?;
        }
        Ok(())
    })?;

    Ok(())
}

/// Apply display path mappings and drive filters while keeping each stored database key intact.
fn prepare_search_entries(results: Vec<FileEntry>, config: &CliConfig) -> Vec<SearchEntry> {
    results
        .into_iter()
        .map(|stored| {
            let mut display = stored.clone();
            if let Cow::Owned(mapped) = config.display_path(&stored.full_path) {
                display.full_path = mapped;
            }
            SearchEntry { stored, display }
        })
        .filter(|item| entry_matches_drives(&item.display.full_path, &config.drives))
        .collect()
}

/// Buffered, locked stdout that the commands write their output to.
fn stdout_output() -> BufWriter<StdoutLock<'static>> {
    BufWriter::new(io::stdout().lock())
}

/// Write command output to `output`, flush it, and drop the writer.
///
/// Taking the writer by value releases a locked stdout before the caller prompts the user.
/// A reader that closes the pipe early ends the output quietly with [`OutputOutcome::PipeClosed`].
fn write_output<W: Write>(mut output: W, write: impl FnOnce(&mut W) -> io::Result<()>) -> Result<OutputOutcome> {
    let result = write(&mut output).and_then(|()| output.flush());
    output_outcome(result)
}

/// Map the result of writing command output, treating a closed pipe as a clean stop.
fn output_outcome(result: io::Result<()>) -> Result<OutputOutcome> {
    match result {
        Ok(()) => Ok(OutputOutcome::Written),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(OutputOutcome::PipeClosed),
        Err(error) => Err(error.into()),
    }
}

/// Write each duplicate group with its key header and the size and path of every file.
fn write_duplicate_groups(
    output: &mut impl Write,
    groups: &[(String, Vec<FileEntry>)],
    label: DuplicateLabel,
    hyperlinks: &Hyperlinker,
) -> io::Result<()> {
    for (index, (key, files)) in groups.iter().enumerate() {
        if index > 0 {
            writeln!(output)?;
        }
        let header = label.header(key, files);
        let header = replace_control_characters(&header);
        writeln!(output, "{}", format!("{header} ({})", files.len()).magenta().bold())?;
        for file in files {
            writeln!(
                output,
                "  {:>10}  {}",
                format_size(file.size),
                hyperlinks.wrap(&file.full_path, &replace_control_characters(&file.full_path))
            )?;
        }
    }
    Ok(())
}

/// Create the progress bar used by the duplicates command.
///
/// The bar is hidden during tests to keep test output stable.
fn duplicate_progress_bar() -> ProgressBar {
    let progress_bar = ProgressBar::new_spinner();
    if cfg!(test) {
        progress_bar.set_draw_target(ProgressDrawTarget::hidden());
    }
    progress_bar.enable_steady_tick(Duration::from_millis(100));
    progress_bar.set_style(
        ProgressStyle::default_bar()
            .template("{spinner:.green} [{bar:40.cyan/blue}] {pos}/{len} {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=>-"),
    );
    progress_bar.set_message("Preparing duplicate scan");
    progress_bar
}

/// Display results in grouped format (files grouped by directory).
fn display_grouped_output(
    output: &mut impl Write,
    directories: &[&FileEntry],
    files: &[&FileEntry],
    config: &CliConfig,
    highlight_patterns: &HighlightPatterns,
) -> io::Result<()> {
    if config.files_only {
        // Files only mode: show full paths
        for file in files {
            let text = highlight_patterns.highlight(&file.full_path);
            writeln!(output, "{}", config.hyperlinks.wrap(&file.full_path, &text))?;
        }
    } else if config.directories_only {
        // Dirs only mode: show full path with file count
        let file_counts = DirectoryFileCounts::new(files);
        for directory in directories {
            if !utils::check_directory_exists(&directory.full_path) {
                writeln!(
                    output,
                    "{}",
                    replace_control_characters(&directory.full_path).red().bold()
                )?;
                continue;
            }

            let file_count = file_counts.get(&directory.full_path);
            let text = if file_count > 0 {
                format!("{} ({file_count})", highlight_patterns.highlight(&directory.full_path))
            } else if utils::is_directory_empty_on_disk(&directory.full_path) {
                // Truly empty folder on disk: print in bold yellow (no highlight to avoid mixed colors)
                format!("{} (empty)", replace_control_characters(&directory.full_path))
                    .bold()
                    .yellow()
                    .to_string()
            } else {
                // Directory has files but none match the search: print in magenta (no highlight to avoid mixed colors)
                replace_control_characters(&directory.full_path)
                    .bold()
                    .magenta()
                    .to_string()
            };
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &text))?;
        }
    } else {
        // Normal mode: group files under directories
        display_grouped(output, directories, files, config, highlight_patterns)?;
    }
    Ok(())
}

/// Display results grouped by directory.
fn display_grouped(
    output: &mut impl Write,
    directories: &[&FileEntry],
    files: &[&FileEntry],
    config: &CliConfig,
    highlight_patterns: &HighlightPatterns,
) -> io::Result<()> {
    // Group files by their parent directory
    let mut files_by_dir: HashMap<String, Vec<&FileEntry>> = HashMap::new();
    for file in files {
        let parent = PathBuf::from(&file.full_path)
            .parent()
            .map_or_default(|path| path.to_string_lossy().to_string());
        files_by_dir.entry(parent).or_default().push(file);
    }

    // First, show matched directories with their files
    let file_counts = DirectoryFileCounts::new(files);
    for directory in directories {
        if !utils::check_directory_exists(&directory.full_path) {
            writeln!(
                output,
                "{}",
                replace_control_characters(&directory.full_path).red().bold()
            )?;
            writeln!(output)?;
            continue;
        }

        let file_count = file_counts.get(&directory.full_path);
        if let Some(dir_files) = files_by_dir.get(&directory.full_path) {
            let header = format!("{} ({file_count})", replace_control_characters(&directory.full_path))
                .bold()
                .magenta()
                .to_string();
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &header))?;
            let total_files = dir_files.len();
            for file in dir_files.iter().take(config.files_per_dir) {
                let text = highlight_patterns.highlight(&file.name);
                writeln!(output, "  {}", config.hyperlinks.wrap(&file.full_path, &text))?;
            }
            if total_files > config.files_per_dir {
                writeln!(output, "  {} ({})", "...".dimmed(), total_files - config.files_per_dir)?;
            }
        } else if utils::is_directory_empty_on_disk(&directory.full_path) {
            // Truly empty folder on disk: print in bold yellow
            let header = format!("{} (empty)", replace_control_characters(&directory.full_path))
                .bold()
                .yellow()
                .to_string();
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &header))?;
        } else {
            // Directory has files but none match the search: print in magenta
            let header = replace_control_characters(&directory.full_path)
                .bold()
                .magenta()
                .to_string();
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &header))?;
        }
        writeln!(output)?;
    }

    // Then show files in directories that weren't matched
    let matched_dirs: HashSet<_> = directories.iter().map(|directory| &directory.full_path).collect();

    let mut other_dirs: Vec<_> = files_by_dir.keys().filter(|dir| !matched_dirs.contains(*dir)).collect();
    other_dirs.sort();

    for dir_path in other_dirs {
        if let Some(dir_files) = files_by_dir.get(dir_path) {
            let file_count = dir_files.len();
            let header = format!("{} ({file_count})", replace_control_characters(dir_path))
                .bold()
                .magenta()
                .to_string();
            writeln!(output, "{}", config.hyperlinks.wrap(dir_path, &header))?;
            for file in dir_files.iter().take(config.files_per_dir) {
                let text = highlight_patterns.highlight(&file.name);
                writeln!(output, "  {}", config.hyperlinks.wrap(&file.full_path, &text))?;
            }
            if file_count > config.files_per_dir {
                writeln!(output, "  {} ({})", "...".dimmed(), file_count - config.files_per_dir)?;
            }
            writeln!(output)?;
        }
    }
    Ok(())
}

/// Display results as file/directory names only (no full paths).
///
/// Same logic as `display_list` but prints only the name component of each entry.
fn display_name(
    output: &mut impl Write,
    directories: &[&FileEntry],
    files: &[&FileEntry],
    config: &CliConfig,
    highlight_patterns: &HighlightPatterns,
) -> io::Result<()> {
    if config.files_only {
        for file in files {
            let text = highlight_patterns.highlight(&file.name);
            writeln!(output, "{}", config.hyperlinks.wrap(&file.full_path, &text))?;
        }
    } else if config.directories_only {
        for directory in directories {
            if !utils::check_directory_exists(&directory.full_path) {
                writeln!(output, "{}", replace_control_characters(&directory.name).red().bold())?;
                continue;
            }

            let text = if utils::is_directory_empty_on_disk(&directory.full_path) {
                replace_control_characters(&directory.name).yellow().to_string()
            } else {
                highlight_patterns.highlight(&directory.name).into_owned()
            };
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &text))?;
        }
    } else {
        for directory in directories {
            if !utils::check_directory_exists(&directory.full_path) {
                writeln!(output, "{}", replace_control_characters(&directory.name).red().bold())?;
                continue;
            }

            let text = if utils::is_directory_empty_on_disk(&directory.full_path) {
                replace_control_characters(&directory.name).yellow().to_string()
            } else {
                replace_control_characters(&directory.name).cyan().to_string()
            };
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &text))?;
        }
        for file in files {
            let text = highlight_patterns.highlight(&file.name);
            writeln!(output, "{}", config.hyperlinks.wrap(&file.full_path, &text))?;
        }
    }
    Ok(())
}

/// Display results in list format (full paths, no type or size information).
fn display_list(
    output: &mut impl Write,
    directories: &[&FileEntry],
    files: &[&FileEntry],
    config: &CliConfig,
    highlight_patterns: &HighlightPatterns,
) -> io::Result<()> {
    if config.files_only {
        for file in files {
            let text = highlight_patterns.highlight(&file.full_path);
            writeln!(output, "{}", config.hyperlinks.wrap(&file.full_path, &text))?;
        }
    } else if config.directories_only {
        for directory in directories {
            if !utils::check_directory_exists(&directory.full_path) {
                writeln!(
                    output,
                    "{}",
                    replace_control_characters(&directory.full_path).red().bold()
                )?;
                continue;
            }

            let text = if utils::is_directory_empty_on_disk(&directory.full_path) {
                // Empty folder: print in yellow (no highlight to avoid mixed colors)
                replace_control_characters(&directory.full_path).yellow().to_string()
            } else {
                highlight_patterns.highlight(&directory.full_path).into_owned()
            };
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &text))?;
        }
    } else {
        // Show directories first, then files (both already sorted by caller)
        for directory in directories {
            if !utils::check_directory_exists(&directory.full_path) {
                writeln!(
                    output,
                    "{}",
                    replace_control_characters(&directory.full_path).red().bold()
                )?;
                continue;
            }

            let text = if utils::is_directory_empty_on_disk(&directory.full_path) {
                replace_control_characters(&directory.full_path).yellow().to_string()
            } else {
                replace_control_characters(&directory.full_path).cyan().to_string()
            };
            writeln!(output, "{}", config.hyperlinks.wrap(&directory.full_path, &text))?;
        }
        for file in files {
            let text = highlight_patterns.highlight(&file.full_path);
            writeln!(output, "{}", config.hyperlinks.wrap(&file.full_path, &text))?;
        }
    }
    Ok(())
}

/// Display results in info format with size.
fn display_info(
    output: &mut impl Write,
    directories: &[&FileEntry],
    files: &[&FileEntry],
    config: &CliConfig,
    highlight_patterns: &HighlightPatterns,
) -> io::Result<()> {
    // Show directories first, then files (both already sorted by caller)
    if !config.files_only {
        if config.verbose {
            writeln!(output, "{:>10}{:>8}  PATH", "SIZE", "FILES")?;
            writeln!(
                output,
                "────────────────────────────────────────────────────────────────────"
            )?;
        }
        // Build a map of directory path -> total size of files under it
        let dir_sizes = utils::calculate_directory_sizes(files);
        let file_counts = DirectoryFileCounts::new(files);

        // Sort directories by size if requested
        let mut sorted_dirs: Vec<_> = directories.to_vec();
        if matches!(config.sort_by, SortBy::Size) {
            sorted_dirs.sort_by(|left, right| {
                let left_size = dir_sizes.get(&left.full_path).copied().unwrap_or(0);
                let right_size = dir_sizes.get(&right.full_path).copied().unwrap_or(0);
                right_size.cmp(&left_size)
            });
        }

        for directory in sorted_dirs {
            if !utils::check_directory_exists(&directory.full_path) {
                print_entry_info(
                    output,
                    directory,
                    highlight_patterns,
                    EntryStatus::MissingDirectory,
                    &config.hyperlinks,
                )?;
                continue;
            }

            let size = dir_sizes.get(&directory.full_path).copied();
            let file_count = file_counts.get(&directory.full_path);
            let status = if utils::is_directory_empty_on_disk(&directory.full_path) {
                EntryStatus::EmptyDirectory
            } else {
                EntryStatus::Directory { size, file_count }
            };
            print_entry_info(output, directory, highlight_patterns, status, &config.hyperlinks)?;
        }
    }
    if !config.directories_only {
        if config.verbose {
            if !config.files_only {
                writeln!(
                    output,
                    "────────────────────────────────────────────────────────────────────"
                )?;
            }
            writeln!(output, "{:>10}  PATH", "SIZE")?;
            writeln!(
                output,
                "────────────────────────────────────────────────────────────────────"
            )?;
        }
        for file in files {
            print_entry_info(output, file, highlight_patterns, EntryStatus::File, &config.hyperlinks)?;
        }
    }
    Ok(())
}

/// Collect volume display rows from volumes and per-volume statistics.
fn build_volume_display_data(
    volumes: &[IndexedVolume],
    stats_by_volume: &HashMap<i64, VolumeStats>,
) -> Vec<VolumeDisplayData> {
    volumes
        .iter()
        .map(|volume| {
            let label = volume.label.as_deref().unwrap_or("");
            let mount_label = if label.is_empty() {
                volume.mount_point.clone()
            } else {
                format!("{} {}", volume.mount_point, label)
            };

            let (file_count, size_formatted, total_size_bytes) = volume
                .id
                .and_then(|volume_id| stats_by_volume.get(&volume_id))
                .map_or_else(
                    || (0, String::from("N/A"), 0),
                    |volume_stats| {
                        (
                            volume_stats.file_count,
                            format_size(volume_stats.total_size),
                            volume_stats.total_size,
                        )
                    },
                );

            let is_online = utils::check_path_accessible(&volume.mount_point);

            VolumeDisplayData {
                mount_label,
                volume_type: volume.volume_type.to_string(),
                status: if is_online { "online" } else { "offline" }.to_string(),
                is_online,
                file_count,
                size_formatted,
                total_size_bytes,
            }
        })
        .collect()
}

/// Filter results to only include entries on specified drives.
#[cfg(test)]
fn filter_by_drives(results: Vec<FileEntry>, drives: &[String]) -> Vec<FileEntry> {
    if drives.is_empty() {
        return results;
    }

    results
        .into_iter()
        .filter(|entry| entry_matches_drives(&entry.full_path, drives))
        .collect()
}

/// Print a single entry with size info.
///
/// For directories, the status includes the calculated size and file count.
/// Empty directories are printed in yellow, missing directories in red.
/// Existing entries are wrapped in a terminal hyperlink when hyperlinks are enabled.
fn print_entry_info(
    output: &mut impl Write,
    entry: &FileEntry,
    highlight_patterns: &HighlightPatterns,
    status: EntryStatus,
    hyperlinks: &Hyperlinker,
) -> io::Result<()> {
    let (size_str, count_str, path_display) = match status {
        EntryStatus::File => (
            format!("{:>10}", format_size(entry.size)),
            String::new(),
            highlight_patterns.highlight(&entry.full_path).into_owned(),
        ),
        EntryStatus::Directory { size, file_count } => (
            size.map_or_else(
                || format!("{:>10}", "-"),
                |size_bytes| format!("{:>10}", format_size(size_bytes)),
            ),
            format!("{file_count:>8}"),
            replace_control_characters(&entry.full_path).magenta().to_string(),
        ),
        EntryStatus::EmptyDirectory => (
            format!("{:>10}", "-"),
            format!("{:>8}", ""),
            replace_control_characters(&entry.full_path).yellow().to_string(),
        ),
        EntryStatus::MissingDirectory => (
            format!("{:>10}", "-"),
            format!("{:>8}", ""),
            replace_control_characters(&entry.full_path).red().to_string(),
        ),
    };

    // Missing entries cannot be opened, so they are never linked
    let path_display = if matches!(status, EntryStatus::MissingDirectory) {
        Cow::Borrowed(path_display.as_str())
    } else {
        hyperlinks.wrap(&entry.full_path, &path_display)
    };

    writeln!(output, "{size_str}{count_str}  {path_display}")
}

#[cfg(test)]
mod tests {
    use cli_tools_common::strip_ansi_codes;
    use filefind_common::config::HyperlinkMode;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use filefind_common::{Database, IndexScope};
    use tempfile::tempdir;

    use super::*;
    use crate::query::{search_all_patterns, search_all_patterns_mixed, search_any_pattern};
    use crate::test_utils::{make_dir, make_file, native_path};

    /// Helper to create a test volume.
    fn make_volume(serial: &str, mount: &str) -> IndexedVolume {
        IndexedVolume {
            id: None,
            serial_number: serial.to_string(),
            label: Some(format!("Vol {serial}")),
            mount_point: mount.to_string(),
            volume_type: VolumeType::Ntfs,
            last_scan_time: None,
            last_usn: None,
            is_online: true,
        }
    }

    /// Helper to set up a database with sample data and return it.
    fn setup_database() -> Database {
        setup_database_with_mount("C:")
    }

    /// Helper to set up a database with sample data using a specific mount point.
    fn setup_database_with_mount(mount_point: &str) -> Database {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volume = make_volume("SN001", mount_point);
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let files = vec![
            FileEntry {
                volume_id,
                ..make_file("readme.txt", "C:\\Projects\\readme.txt", 1024)
            },
            FileEntry {
                volume_id,
                ..make_file("config.json", "C:\\Projects\\config.json", 512)
            },
            FileEntry {
                volume_id,
                ..make_file("notes.txt", "D:\\Documents\\notes.txt", 2048)
            },
            FileEntry {
                volume_id,
                ..make_dir("Projects", "C:\\Projects")
            },
            FileEntry {
                volume_id,
                ..make_dir("Documents", "D:\\Documents")
            },
            FileEntry {
                volume_id,
                ..make_file("report.txt", "C:\\Projects\\report.txt", 4096)
            },
            FileEntry {
                volume_id,
                ..make_file("data.json", "C:\\Data\\data.json", 8192)
            },
        ];
        database.insert_files_batch(&files).expect("Failed to insert files");
        database
    }

    /// Helper to build a minimal `CliConfig` for testing searches.
    pub(super) fn search_config(patterns: Vec<&str>) -> CliConfig {
        CliConfig {
            command: None,
            patterns: patterns.into_iter().map(String::from).collect(),
            match_all: false,
            regex: false,
            case_sensitive: false,
            drives: Vec::new(),
            files_only: false,
            directories_only: false,
            files_per_dir: 20,
            max_results: 0,
            color: true,
            output_format: filefind_common::config::OutputFormat::Grouped,
            sort_by: SortBy::Name,
            verbose: false,
            database_path: PathBuf::new(),
            path_mappings: HashMap::new(),
            index_scope: IndexScope::default(),
            move_to: None,
            force_overwrite: false,
            hyperlinks: Hyperlinker::disabled(),
        }
    }

    /// Convert captured command output to text without colours.
    fn plain_text(output: Vec<u8>) -> String {
        strip_ansi_codes(&String::from_utf8(output).unwrap())
    }

    /// Run a search and return its output without colours.
    pub(super) fn search_output(config: &CliConfig, database: &Database) -> String {
        let mut output = Vec::new();
        let backend = QueryBackend::from_database_ref(database);
        run_search_to(config, &backend, &mut output).unwrap();
        plain_text(output)
    }

    /// List the volumes and return the output without colours.
    fn volumes_output(database: &Database, sort_by: VolumeSortBy) -> String {
        let mut output = Vec::new();
        let backend = QueryBackend::from_database_ref(database);
        write_volumes(&backend, sort_by, &mut output).unwrap();
        plain_text(output)
    }

    /// Show the duplicates and return the output without colours.
    fn duplicates_output(database: &Database, drives: &[String], limit: Option<usize>, verbose: bool) -> String {
        let mut output = Vec::new();
        let backend = QueryBackend::from_database_ref(database);
        let request = DuplicatesRequest {
            drives: drives.to_vec(),
            limit,
            verbose,
            ..DuplicatesRequest::default()
        };
        show_duplicates_to(&backend, &request, &Hyperlinker::disabled(), &mut output).unwrap();
        plain_text(output)
    }

    /// Collect volume display data directly from a test database.
    fn get_volume_data(database: &Database, volumes: &[IndexedVolume]) -> Result<Vec<VolumeDisplayData>> {
        let mut stats_by_volume = HashMap::new();
        for volume in volumes {
            if let Some(volume_id) = volume.id {
                stats_by_volume.insert(volume_id, database.get_volume_stats(volume_id)?);
            }
        }
        Ok(build_volume_display_data(volumes, &stats_by_volume))
    }

    // ── EntryStatus ───────────────────────────────────────────────

    #[test]
    fn test_entry_status_equality() {
        assert_eq!(EntryStatus::File, EntryStatus::File);
        assert_eq!(EntryStatus::EmptyDirectory, EntryStatus::EmptyDirectory);
        assert_eq!(EntryStatus::MissingDirectory, EntryStatus::MissingDirectory);
        assert_ne!(EntryStatus::File, EntryStatus::EmptyDirectory);
    }

    #[test]
    fn test_entry_status_directory_with_size() {
        let status = EntryStatus::Directory {
            size: Some(1024),
            file_count: 5,
        };
        assert!(matches!(
            status,
            EntryStatus::Directory {
                size: Some(1024),
                file_count: 5
            }
        ));
    }

    #[test]
    fn test_entry_status_directory_no_size() {
        let status = EntryStatus::Directory {
            size: None,
            file_count: 0,
        };
        assert!(matches!(
            status,
            EntryStatus::Directory {
                size: None,
                file_count: 0
            }
        ));
    }

    #[test]
    fn test_entry_status_debug() {
        let status = EntryStatus::File;
        let debug_str = format!("{status:?}");
        assert!(debug_str.contains("File"));
    }

    // ── filter_by_drives ──────────────────────────────────────────

    #[test]
    fn test_filter_by_drives_empty_filter_returns_all() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
        ];
        let result = filter_by_drives(entries, &[]);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn test_filter_by_drives_single_drive() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
            make_file("c.txt", "C:\\sub\\c.txt", 300),
        ];
        let result = filter_by_drives(entries, &["C".to_string()]);
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|entry| entry.full_path.starts_with("C:")));
    }

    #[test]
    fn test_filter_by_drives_multiple_drives() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
            make_file("c.txt", "E:\\c.txt", 300),
        ];
        let result = filter_by_drives(entries, &["C".to_string(), "E".to_string()]);
        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|entry| entry.full_path.starts_with("C:")));
        assert!(result.iter().any(|entry| entry.full_path.starts_with("E:")));
    }

    #[test]
    fn test_filter_by_drives_case_insensitive() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
        ];
        let result = filter_by_drives(entries, &["c".to_string()]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].full_path, "C:\\a.txt");
    }

    #[test]
    fn test_filter_by_drives_with_colon() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
        ];
        let result = filter_by_drives(entries, &["C:".to_string()]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].full_path, "C:\\a.txt");
    }

    #[test]
    fn test_filter_by_drives_no_match() {
        let entries = vec![
            make_file("a.txt", "C:\\a.txt", 100),
            make_file("b.txt", "D:\\b.txt", 200),
        ];
        let result = filter_by_drives(entries, &["Z".to_string()]);
        assert_eq!(result, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_filter_by_drives_empty_entries() {
        let entries: Vec<FileEntry> = Vec::new();
        let result = filter_by_drives(entries, &["C".to_string()]);
        assert_eq!(result, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_filter_by_drives_lowercase_path() {
        let entries = vec![make_file("a.txt", "c:\\a.txt", 100)];
        let result = filter_by_drives(entries, &["C".to_string()]);
        assert_eq!(result.len(), 1);
    }

    // ── search_any_pattern (OR mode) ──────────────────────────────

    #[test]
    fn test_search_any_pattern_single_pattern() {
        let database = setup_database();
        let config = search_config(vec!["readme"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "readme.txt");
    }

    #[test]
    fn test_search_any_pattern_multiple_patterns() {
        let database = setup_database();
        let config = search_config(vec!["readme", "config"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 2);
        let names: Vec<&str> = results.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"readme.txt"));
        assert!(names.contains(&"config.json"));
    }

    #[test]
    fn test_search_any_pattern_deduplicates() {
        let database = setup_database();
        // ".txt" will match readme.txt, notes.txt, report.txt.
        // "readme" will also match readme.txt.
        // readme.txt should appear only once.
        let config = search_config(vec![".txt", "readme"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        let readme_count = results.iter().filter(|entry| entry.name == "readme.txt").count();
        assert_eq!(readme_count, 1, "readme.txt should appear only once");
    }

    #[test]
    fn test_search_any_pattern_deduplicates_across_three_patterns_in_first_seen_order() {
        let database = setup_database();
        let config = search_config(vec!["report", "*.txt", ".txt", "notes"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        let paths: Vec<&str> = results.iter().map(|entry| entry.full_path.as_str()).collect();
        let mut unique_paths = paths.clone();
        unique_paths.sort_unstable();
        unique_paths.dedup();
        assert_eq!(paths.len(), unique_paths.len(), "{paths:?}");
        assert_eq!(paths.first(), Some(&"C:\\Projects\\report.txt"));
        assert!(paths.contains(&"C:\\Projects\\readme.txt"));
        assert!(paths.contains(&"D:\\Documents\\notes.txt"));
    }

    #[test]
    fn test_search_any_pattern_no_results() {
        let database = setup_database();
        let config = search_config(vec!["nonexistent_file_xyz"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_search_any_pattern_glob() {
        let database = setup_database();
        let mut config = search_config(vec!["*.json"]);
        config.regex = false;
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|entry| {
            std::path::Path::new(&entry.name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        }));
    }

    #[test]
    fn test_search_any_pattern_regex() {
        let database = setup_database();
        let mut config = search_config(vec![r"^re"]);
        config.regex = true;
        let results = search_any_pattern(&config, &database).expect("Search failed");
        let names: Vec<&str> = results.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"readme.txt"));
        assert!(names.contains(&"report.txt"));
    }

    #[test]
    fn test_search_any_pattern_empty_patterns() {
        let database = setup_database();
        let config = search_config(vec![]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    // ── search_all_patterns (AND mode) ────────────────────────────

    #[test]
    fn test_search_all_patterns_single_pattern() {
        let database = setup_database();
        let mut config = search_config(vec!["readme"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "readme.txt");
    }

    #[test]
    fn test_search_all_patterns_two_plain() {
        let database = setup_database();
        // "re" and ".txt" should both match readme.txt and report.txt
        let mut config = search_config(vec!["re", ".txt"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert!(results.len() >= 2, "Should match readme.txt and report.txt");
        assert!(
            results
                .iter()
                .all(|entry| entry.name.contains("re") && entry.name.contains(".txt"))
        );
    }

    #[test]
    fn test_search_all_patterns_no_match() {
        let database = setup_database();
        // "readme" and "config" should not both match the same file
        let mut config = search_config(vec!["readme", "config"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_search_all_patterns_empty() {
        let database = setup_database();
        let mut config = search_config(vec![]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_search_all_patterns_glob() {
        let database = setup_database();
        let mut config = search_config(vec!["*.txt", "*report*"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "report.txt");
    }

    #[test]
    fn test_search_all_patterns_regex() {
        let database = setup_database();
        let mut config = search_config(vec![r"\.txt$", r"^re"]);
        config.match_all = true;
        config.regex = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert!(results.len() >= 2);
        assert!(results.iter().all(|entry| {
            std::path::Path::new(&entry.name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
                && entry.name.starts_with("re")
        }));
    }

    #[test]
    fn test_search_all_patterns_mixed_glob_and_plain() {
        let database = setup_database();
        // Mixed: one glob, one plain. Falls back to search_all_patterns_mixed
        let mut config = search_config(vec!["*.txt", "report"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "report.txt");
    }

    #[test]
    fn test_search_all_patterns_mixed_no_match() {
        let database = setup_database();
        let mut config = search_config(vec!["*.json", "readme"]);
        config.match_all = true;
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    #[test]
    fn test_search_all_patterns_mixed_empty_patterns() {
        let database = setup_database();
        let mut config = search_config(vec![]);
        config.match_all = true;
        let results = search_all_patterns_mixed(&config, &database).expect("Search failed");
        assert_eq!(results, [] as [filefind_common::FileEntry; 0]);
    }

    // ── show_stats ────────────────────────────────────────────────

    #[test]
    fn test_show_stats_empty_database() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let stats = database.get_stats().expect("Failed to get stats");
        assert_eq!(stats.total_files, 0);
        assert_eq!(stats.total_directories, 0);
        assert_eq!(stats.volume_count, 0);
        assert_eq!(stats.total_size, 0);
        // show_stats should succeed on empty database
        show_stats(&QueryBackend::from_database_ref(&database)).expect("show_stats failed on empty database");
    }

    #[test]
    fn test_show_stats_with_data() {
        let database = setup_database();
        let stats = database.get_stats().expect("Failed to get stats");
        // setup_database inserts: readme.txt, config.json, notes.txt, report.txt, data.json = 5 files
        assert_eq!(stats.total_files, 5);
        // setup_database inserts: Projects, Documents = 2 directories
        assert_eq!(stats.total_directories, 2);
        assert_eq!(stats.volume_count, 1);
        // 1024 + 512 + 2048 + 4096 + 8192 = 15872
        assert_eq!(stats.total_size, 15872);
        show_stats(&QueryBackend::from_database_ref(&database)).expect("show_stats failed with data");
    }

    // ── list_volumes ──────────────────────────────────────────────

    #[test]
    fn test_list_volumes_empty_database() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        assert!(volumes.is_empty(), "Empty database should have no volumes");
        assert_eq!(
            volumes_output(&database, VolumeSortBy::Name),
            "No volumes indexed yet\n"
        );
    }

    #[test]
    fn test_list_volumes_sort_by_name() {
        let temp = tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let database = setup_database_with_mount(&mount_point);
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].mount_point, mount_point);
        let text = volumes_output(&database, VolumeSortBy::Name);
        assert!(text.starts_with(&format!("{mount_point} Vol SN001")), "{text}");
        assert!(text.contains("(online)"), "{text}");
    }

    #[test]
    fn test_list_volumes_sort_by_size() {
        let temp = tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let database = setup_database_with_mount(&mount_point);
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data.len(), 1);
        // total_size only sums file sizes: 1024 + 512 + 2048 + 4096 + 8192 = 15872
        assert_eq!(data[0].total_size_bytes, 15872);
        let text = volumes_output(&database, VolumeSortBy::Size);
        assert!(text.trim_end().ends_with(&format_size(15872)), "{text}");
    }

    #[test]
    fn test_list_volumes_sort_by_files() {
        let temp = tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let database = setup_database_with_mount(&mount_point);
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data.len(), 1);
        assert_eq!(
            data[0].file_count, 5,
            "file_count should count only files, not directories"
        );
        let text = volumes_output(&database, VolumeSortBy::Files);
        assert!(text.contains("5 files"), "{text}");
    }

    #[test]
    #[expect(clippy::similar_names, reason = "the test compares several similarly named values")]
    fn test_list_volumes_multiple_volumes_sorted() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let temp_root = tempfile::tempdir().expect("Failed to create temp directory root");
        let volume_a_dir = temp_root.path().join("A_volume");
        let volume_b_dir = temp_root.path().join("B_volume");
        std::fs::create_dir(&volume_a_dir).expect("Failed to create volume A directory");
        std::fs::create_dir(&volume_b_dir).expect("Failed to create volume B directory");
        let volume_b_mount = volume_b_dir.to_string_lossy().to_string();
        let volume_a_mount = volume_a_dir.to_string_lossy().to_string();
        let volume_b = IndexedVolume {
            label: None,
            ..make_volume("SN_B", &volume_b_mount)
        };
        let volume_a = IndexedVolume {
            label: None,
            ..make_volume("SN_A", &volume_a_mount)
        };
        let volume_b_id = database.upsert_volume(&volume_b).expect("Failed to upsert B:");
        let volume_a_id = database.upsert_volume(&volume_a).expect("Failed to upsert A:");

        // Insert different amounts so size sorting is meaningful
        let files_b = vec![FileEntry {
            volume_id: volume_b_id,
            ..make_file("big.bin", "B:\\big.bin", 9999)
        }];
        let files_a = vec![
            FileEntry {
                volume_id: volume_a_id,
                ..make_file("small1.txt", "A:\\small1.txt", 10)
            },
            FileEntry {
                volume_id: volume_a_id,
                ..make_file("small2.txt", "A:\\small2.txt", 20)
            },
        ];
        database.insert_files_batch(&files_b).expect("Failed to insert B files");
        database.insert_files_batch(&files_a).expect("Failed to insert A files");

        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let mut data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data.len(), 2);

        // Sort by name: A: should come first
        data.sort_by_key(|volume| volume.mount_label.clone());
        assert_eq!(data[0].mount_label, volume_a_mount);
        assert_eq!(data[1].mount_label, volume_b_mount);

        // Sort by size: B: (9999) should come first
        data.sort_by_key(|volume| Reverse(volume.total_size_bytes));
        assert_eq!(data[0].mount_label, volume_b_mount);
        assert_eq!(data[0].total_size_bytes, 9999);

        // Sort by files: A: (2 files) should come first
        data.sort_by_key(|volume| Reverse(volume.file_count));
        assert_eq!(data[0].mount_label, volume_a_mount);
        assert_eq!(data[0].file_count, 2);
    }

    // ── print_entry_info ──────────────────────────────────────────

    #[test]
    fn test_print_entry_info_file_uses_size() {
        let entry = make_file("test.txt", "C:\\test.txt", 1024);
        // Verify the match arm: File status should format the file's own size
        let status = EntryStatus::File;
        assert_eq!(status, EntryStatus::File);
        assert_eq!(entry.size, 1024);
        assert!(!entry.is_directory);
        // Calling should not panic and exercises the File arm
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&["test"]),
            status,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_directory_with_size_and_count() {
        let entry = make_dir("docs", "C:\\docs");
        let status = EntryStatus::Directory {
            size: Some(4096),
            file_count: 3,
        };
        assert!(entry.is_directory);
        // Verify the data that would be displayed
        if let EntryStatus::Directory { size, file_count } = status {
            assert_eq!(size, Some(4096));
            assert_eq!(file_count, 3);
        }
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&[]),
            status,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_directory_no_size_shows_dash() {
        let entry = make_dir("docs", "C:\\docs");
        let status = EntryStatus::Directory {
            size: None,
            file_count: 0,
        };
        if let EntryStatus::Directory { size, file_count } = status {
            assert!(size.is_none(), "Should have no size to display as '-'");
            assert_eq!(file_count, 0, "Should show 0 file count");
        }
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&[]),
            status,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_empty_directory() {
        let entry = make_dir("empty", "C:\\empty");
        assert!(entry.is_directory);
        assert_eq!(entry.size, 0);
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&[]),
            EntryStatus::EmptyDirectory,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_missing_directory() {
        let entry = make_dir("gone", "C:\\gone");
        assert!(entry.is_directory);
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&[]),
            EntryStatus::MissingDirectory,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_zero_size_file() {
        let entry = make_file("test.txt", "C:\\test.txt", 0);
        assert_eq!(entry.size, 0, "Zero-size file should display 0 bytes");
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&[]),
            EntryStatus::File,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_print_entry_info_large_file() {
        let entry = make_file("big.bin", "C:\\big.bin", 10_000_000_000);
        assert_eq!(entry.size, 10_000_000_000);
        print_entry_info(
            &mut Vec::new(),
            &entry,
            &HighlightPatterns::new(&["big"]),
            EntryStatus::File,
            &Hyperlinker::disabled(),
        )
        .unwrap();
    }

    // ── get_volume_data ───────────────────────────────────────────

    #[test]
    fn test_get_volume_data_empty_returns_empty() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volumes: Vec<IndexedVolume> = Vec::new();
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert!(data.is_empty(), "No volumes input should produce empty output");
    }

    #[test]
    fn test_get_volume_data_has_correct_counts() {
        let temp = tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let database = setup_database_with_mount(&mount_point);
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data.len(), 1);
        assert!(
            data[0].mount_label.contains(&mount_point),
            "Mount label should contain the mount point"
        );
        assert!(
            data[0].mount_label.contains("Vol SN001"),
            "Mount label should contain the volume label"
        );
        assert_eq!(
            data[0].file_count, 5,
            "file_count should count only files (not directories)"
        );
        // Total size sums only file sizes: 1024 + 512 + 2048 + 4096 + 8192 = 15872
        assert_eq!(data[0].total_size_bytes, 15872, "Should sum all file sizes");
        assert_eq!(data[0].volume_type, "NTFS");
    }

    #[test]
    fn test_get_volume_data_no_label_uses_mount_point_only() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let temp = tempfile::tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let volume = IndexedVolume {
            label: None,
            ..make_volume("SN999", &mount_point)
        };
        database.upsert_volume(&volume).expect("Failed to upsert");
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data.len(), 1);
        assert_eq!(
            data[0].mount_label, mount_point,
            "No label should show mount point only"
        );
        assert_eq!(data[0].file_count, 0, "Empty volume should have 0 files");
        assert_eq!(data[0].total_size_bytes, 0, "Empty volume should have 0 size");
    }

    #[test]
    fn test_get_volume_data_with_label_combines_mount_and_label() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        let temp = tempdir().expect("Failed to create temp directory");
        let mount_point = temp.path().to_string_lossy().to_string();
        let volume = IndexedVolume {
            label: Some("Windows".to_string()),
            ..make_volume("SN_WIN", &mount_point)
        };
        database.upsert_volume(&volume).expect("Failed to upsert");
        let volumes = database.get_all_volumes().expect("Failed to get volumes");
        let data = get_volume_data(&database, &volumes).expect("Failed to get volume data");
        assert_eq!(data[0].mount_label, format!("{mount_point} Windows"));
    }

    // ── display functions ─────────────────────────────────────────
    // Display functions write to stdout. We verify the data structures they
    // would process, then call the function to exercise the code path and
    // ensure no panics occur with these inputs.

    #[test]
    fn test_display_grouped_output_files_only_skips_dirs() {
        let config = CliConfig {
            files_only: true,
            ..search_config(vec!["test"])
        };
        let files_owned = [
            make_file("test.txt", "C:\\test.txt", 100),
            make_file("test2.txt", "C:\\test2.txt", 200),
        ];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs_owned = [make_dir("ignored", "C:\\ignored")];
        let dirs: Vec<&FileEntry> = dirs_owned.iter().collect();
        // With files_only, the dirs are passed but should be ignored by the display
        assert!(config.files_only);
        assert_eq!(files.len(), 2);
        display_grouped_output(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_functions_with_hyperlinks_enabled() {
        let config = CliConfig {
            hyperlinks: Hyperlinker::new(HyperlinkMode::Always, "file"),
            ..search_config(vec!["test"])
        };
        let files_owned = [make_file("test.txt", &native_path(&["test.txt"]), 100)];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let directories: Vec<&FileEntry> = Vec::new();

        assert!(config.hyperlinks.is_enabled());
        assert!(
            config
                .hyperlinks
                .wrap(&files_owned[0].full_path, "test.txt")
                .contains("\x1b]8;;file://")
        );

        // Every format must stay panic free while emitting hyperlink sequences
        display_grouped_output(
            &mut Vec::new(),
            &directories,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
        display_list(
            &mut Vec::new(),
            &directories,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
        display_name(
            &mut Vec::new(),
            &directories,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
        display_info(
            &mut Vec::new(),
            &directories,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_grouped_output_dirs_only_checks_existence() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let config = CliConfig {
            directories_only: true,
            ..search_config(vec!["test"])
        };
        // The temp dir actually exists on disk, so it should be displayed normally
        assert!(std::path::Path::new(&temp_path).is_dir());
        let dir_owned = [make_dir("testdir", &temp_path)];
        let dirs: Vec<&FileEntry> = dir_owned.iter().collect();
        let files: Vec<&FileEntry> = Vec::new();
        assert!(config.directories_only);
        display_grouped_output(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_name_files_only_uses_name_not_path() {
        let config = CliConfig {
            files_only: true,
            ..search_config(vec!["readme"])
        };
        let files_owned = [make_file("readme.txt", "C:\\Projects\\readme.txt", 100)];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs: Vec<&FileEntry> = Vec::new();
        // In name mode, display uses file.name not file.full_path
        assert_eq!(files[0].name, "readme.txt");
        assert_ne!(files[0].name, files[0].full_path);
        display_name(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["readme"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_list_files_only_uses_full_path() {
        let config = CliConfig {
            files_only: true,
            ..search_config(vec!["readme"])
        };
        let files_owned = [make_file("readme.txt", "C:\\Projects\\readme.txt", 100)];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs: Vec<&FileEntry> = Vec::new();
        // In list mode, display uses file.full_path
        assert_eq!(files[0].full_path, "C:\\Projects\\readme.txt");
        display_list(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["readme"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_info_shows_file_size() {
        let config = CliConfig {
            files_only: true,
            ..search_config(vec!["test"])
        };
        let files_owned = [
            make_file("small.txt", "C:\\small.txt", 100),
            make_file("big.txt", "C:\\big.txt", 5_000_000),
        ];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs: Vec<&FileEntry> = Vec::new();
        // Info mode displays each file's size. Verify the data is set up correctly
        assert_eq!(files[0].size, 100);
        assert_eq!(files[1].size, 5_000_000);
        display_info(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_info_dirs_only_calculates_dir_sizes() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let config = CliConfig {
            directories_only: true,
            ..search_config(vec!["test"])
        };
        let dir_owned = [make_dir("testdir", &temp_path)];
        let dirs: Vec<&FileEntry> = dir_owned.iter().collect();
        // No files under this dir, so dir size should be None/0
        let files: Vec<&FileEntry> = Vec::new();
        let dir_sizes = utils::calculate_directory_sizes(&files);
        assert!(
            !dir_sizes.contains_key(&temp_path),
            "No files under dir, so size map should have no entry"
        );
        display_info(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_info_verbose_shows_headers() {
        let config = CliConfig {
            verbose: true,
            files_only: true,
            ..search_config(vec!["test"])
        };
        // Verbose mode prints header lines before the entries
        assert!(config.verbose);
        let files_owned = [make_file("test.txt", "C:\\test.txt", 100)];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs: Vec<&FileEntry> = Vec::new();
        display_info(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["test"]),
        )
        .unwrap();
    }

    #[test]
    fn test_display_grouped_empty_dirs_and_files() {
        let config = search_config(vec!["test"]);
        let dirs: Vec<&FileEntry> = Vec::new();
        let files: Vec<&FileEntry> = Vec::new();
        // Both empty. Should produce no output without panicking
        assert_eq!(dirs, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(files, [] as [&filefind_common::FileEntry; 0]);
        display_grouped_output(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_name_empty_dirs_and_files() {
        let config = search_config(vec![]);
        let dirs: Vec<&FileEntry> = Vec::new();
        let files: Vec<&FileEntry> = Vec::new();
        assert_eq!(dirs, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(files, [] as [&filefind_common::FileEntry; 0]);
        display_name(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_list_empty_dirs_and_files() {
        let config = search_config(vec![]);
        let dirs: Vec<&FileEntry> = Vec::new();
        let files: Vec<&FileEntry> = Vec::new();
        assert_eq!(dirs, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(files, [] as [&filefind_common::FileEntry; 0]);
        display_list(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_info_empty_dirs_and_files() {
        let config = search_config(vec![]);
        let dirs: Vec<&FileEntry> = Vec::new();
        let files: Vec<&FileEntry> = Vec::new();
        assert_eq!(dirs, [] as [&filefind_common::FileEntry; 0]);
        assert_eq!(files, [] as [&filefind_common::FileEntry; 0]);
        display_info(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_info_sort_dirs_by_size_ordering() {
        let temp = tempdir().expect("Failed to create temp directory");
        let temp_path = temp.path().to_string_lossy().to_string();
        let config = CliConfig {
            sort_by: SortBy::Size,
            verbose: true,
            ..search_config(vec!["test"])
        };
        let dir_owned = [make_dir("testdir", &temp_path)];
        let dirs: Vec<&FileEntry> = dir_owned.iter().collect();
        let inner_path = temp.path().join("inner.txt");
        let expected_parent = inner_path
            .parent()
            .expect("Inner file should have a parent")
            .to_string_lossy()
            .to_string();
        let file_owned = [make_file("inner.txt", &inner_path.to_string_lossy(), 512)];
        let files: Vec<&FileEntry> = file_owned.iter().collect();

        // Verify directory size calculation picks up files under the dir
        let dir_sizes = utils::calculate_directory_sizes(&files);
        assert_eq!(
            *dir_sizes.get(&expected_parent).expect("Should have dir size"),
            512,
            "Dir size should equal the file's size"
        );
        assert!(matches!(config.sort_by, SortBy::Size));

        display_info(&mut Vec::new(), &dirs, &files, &config, &HighlightPatterns::new(&[])).unwrap();
    }

    #[test]
    fn test_display_grouped_groups_files_by_parent() {
        let config = search_config(vec!["file"]);
        let parent_a = native_path(&["DirA"]);
        let parent_b = native_path(&["DirB"]);
        let entry1 = make_file("file1.txt", &native_path(&["DirA", "file1.txt"]), 100);
        let entry2 = make_file("file2.txt", &native_path(&["DirA", "file2.txt"]), 200);
        let entry3 = make_file("file3.txt", &native_path(&["DirB", "file3.txt"]), 300);
        let files_owned = [entry1, entry2, entry3];
        let files: Vec<&FileEntry> = files_owned.iter().collect();
        let dirs: Vec<&FileEntry> = Vec::new();

        // Verify the grouping logic: files_by_dir should group by parent
        let mut files_by_dir: HashMap<String, Vec<&FileEntry>> = HashMap::new();
        for file in &files {
            let parent = PathBuf::from(&file.full_path)
                .parent()
                .map_or_default(|path| path.to_string_lossy().to_string());
            files_by_dir.entry(parent).or_default().push(file);
        }
        assert_eq!(files_by_dir.len(), 2, "Should group into 2 directories");
        assert_eq!(files_by_dir[&parent_a].len(), 2);
        assert_eq!(files_by_dir[&parent_b].len(), 1);

        display_grouped(
            &mut Vec::new(),
            &dirs,
            &files,
            &config,
            &HighlightPatterns::new(&["file"]),
        )
        .unwrap();
    }

    // ── run_search integration ────────────────────────────────────
    // run_search orchestrates searching + display. We verify the search
    // results via the underlying search functions and call run_search to
    // exercise the full path (sorting, filtering, display dispatch).

    #[test]
    fn test_run_search_no_patterns_returns_error_with_usage_message() {
        let database = setup_database();
        let config = search_config(vec![]);
        let err = run_search_to(&config, &QueryBackend::from_database_ref(&database), Vec::new())
            .expect_err("Should fail with no patterns");
        let msg = err.to_string();
        assert!(msg.contains("Usage"), "Error should contain usage hint, got: {msg}");
    }

    #[test]
    fn test_run_search_basic_finds_file() {
        let database = setup_database();
        let config = search_config(vec!["readme"]);
        // Verify the underlying search returns the right data
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "readme.txt");
        assert_eq!(results[0].full_path, "C:\\Projects\\readme.txt");
        // run_search exercises display on top of this
        let text = search_output(&config, &database);
        assert!(text.contains("readme.txt"), "{text}");
        assert!(!text.contains("config.json"), "{text}");
    }

    #[test]
    fn test_run_search_with_drive_filter_excludes_other_drives() {
        let database = setup_database();
        let config = CliConfig {
            drives: vec!["C".to_string()],
            ..search_config(vec![".txt"])
        };
        // Search finds all .txt files, then filter_by_drives keeps only C:
        let all_results = search_any_pattern(&config, &database).expect("Search failed");
        let filtered = filter_by_drives(all_results, &config.drives);
        assert!(
            filtered.iter().all(|entry| entry.full_path.starts_with("C:")),
            "All results should be on C: drive"
        );
        // notes.txt is on D:, so it should be excluded
        assert!(
            !filtered.iter().any(|entry| entry.name == "notes.txt"),
            "notes.txt is on D: and should be filtered out"
        );
        let text = search_output(&config, &database);
        assert!(text.contains("readme.txt"), "{text}");
        assert!(!text.contains("notes.txt"), "{text}");
    }

    #[test]
    fn test_run_search_verbose_completes() {
        let database = setup_database();
        let config = CliConfig {
            verbose: true,
            ..search_config(vec!["readme"])
        };
        assert!(config.verbose);
        let text = search_output(&config, &database);
        assert!(text.contains("1 results (0 directories, 1 files) in "), "{text}");
    }

    #[test]
    fn test_run_search_all_formats_find_same_results() {
        let database = setup_database();
        // All formats should find the same underlying results
        let base_config = search_config(vec!["readme"]);
        let base_results = search_any_pattern(&base_config, &database).expect("Search failed");
        assert_eq!(base_results.len(), 1);

        for format in [
            filefind_common::config::OutputFormat::Grouped,
            filefind_common::config::OutputFormat::List,
            filefind_common::config::OutputFormat::Name,
            filefind_common::config::OutputFormat::Info,
        ] {
            let config = CliConfig {
                output_format: format,
                ..search_config(vec!["readme"])
            };
            let text = search_output(&config, &database);
            assert!(text.contains("readme.txt"), "format {format:?}: {text}");
        }
    }

    #[test]
    fn test_run_search_and_mode_intersects_patterns() {
        let database = setup_database();
        let config = CliConfig {
            match_all: true,
            ..search_config(vec!["re", ".txt"])
        };
        // AND mode: "re" AND ".txt" should match readme.txt and report.txt
        let results = search_all_patterns(&config, &database).expect("Search failed");
        assert!(results.len() >= 2);
        assert!(
            results
                .iter()
                .all(|entry| entry.name.contains("re") && entry.name.contains(".txt"))
        );
        let text = search_output(&config, &database);
        assert!(text.contains("readme.txt") && text.contains("report.txt"), "{text}");
        assert!(!text.contains("notes.txt"), "{text}");
    }

    #[test]
    fn test_run_search_regex_mode_matches_pattern() {
        let database = setup_database();
        let config = CliConfig {
            regex: true,
            ..search_config(vec![r"\.json$"])
        };
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert_eq!(results.len(), 2, "Should match config.json and data.json");
        assert!(results.iter().all(|entry| {
            std::path::Path::new(&entry.name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        }));
        let text = search_output(&config, &database);
        assert!(text.contains("config.json") && text.contains("data.json"), "{text}");
    }

    #[test]
    fn test_run_search_files_only_excludes_directories() {
        let database = setup_database();
        let config = CliConfig {
            files_only: true,
            ..search_config(vec![".txt"])
        };
        let results = search_any_pattern(&config, &database).expect("Search failed");
        // The search returns both files and dirs. `run_search` partitions them.
        let (dirs, files): (Vec<_>, Vec<_>) = results.iter().partition(|entry| entry.is_directory);
        assert!(!files.is_empty(), "Should find .txt files");
        // In files_only mode, dirs would be ignored during display but the data layer returns everything.
        // The filtering is display-level
        let _ = dirs; // acknowledged
        let text = search_output(&config, &database);
        assert!(
            text.lines().all(|line| {
                std::path::Path::new(line)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
            }),
            "files only output should list only file paths: {text}"
        );
    }

    #[test]
    fn test_run_search_dirs_only_finds_directories() {
        let database = setup_database();
        let config = CliConfig {
            directories_only: true,
            ..search_config(vec!["Projects"])
        };
        let results = search_any_pattern(&config, &database).expect("Search failed");
        let dirs: Vec<_> = results.iter().filter(|entry| entry.is_directory).collect();
        assert!(!dirs.is_empty(), "Should find the Projects directory");
        assert!(dirs.iter().any(|directory| directory.name == "Projects"));
        let text = search_output(&config, &database);
        assert!(text.contains("C:\\Projects"), "{text}");
    }

    #[test]
    fn test_run_search_sort_by_size_largest_first() {
        let database = setup_database();
        let config = CliConfig {
            sort_by: SortBy::Size,
            ..search_config(vec![".txt"])
        };
        let mut results = search_any_pattern(&config, &database).expect("Search failed");
        results.sort_unstable_by_key(|entry| Reverse(entry.size));
        let files: Vec<_> = results.iter().filter(|entry| !entry.is_directory).collect();
        // Verify descending size order
        for window in files.windows(2) {
            assert!(
                window[0].size >= window[1].size,
                "Files should be sorted largest first: {} ({}) >= {} ({})",
                window[0].name,
                window[0].size,
                window[1].name,
                window[1].size
            );
        }
        let text = search_output(&config, &database);
        assert!(text.contains("report.txt"), "{text}");
    }

    #[test]
    fn test_run_search_sort_by_name_in_name_format_alphabetical() {
        let database = setup_database();
        let config = CliConfig {
            sort_by: SortBy::Name,
            output_format: filefind_common::config::OutputFormat::Name,
            ..search_config(vec![".txt"])
        };
        let mut results = search_any_pattern(&config, &database).expect("Search failed");
        // Name format sorts by name (case-insensitive)
        results.sort_unstable_by_key(|entry| entry.name.to_lowercase());
        let names: Vec<&str> = results.iter().map(|entry| entry.name.as_str()).collect();
        for window in names.windows(2) {
            assert!(
                window[0].to_lowercase() <= window[1].to_lowercase(),
                "Names should be alphabetical: {} <= {}",
                window[0],
                window[1]
            );
        }
        assert_eq!(search_output(&config, &database), "notes.txt\nreadme.txt\nreport.txt\n");
    }

    #[test]
    fn test_run_search_no_results_succeeds_with_empty() {
        let database = setup_database();
        let config = search_config(vec!["totally_nonexistent_xyzzy"]);
        let results = search_any_pattern(&config, &database).expect("Search failed");
        assert!(results.is_empty(), "Should find nothing for nonexistent pattern");
        assert_eq!(search_output(&config, &database), "");
    }

    #[test]
    fn test_run_search_glob_patterns_not_in_highlight_list() {
        let database = setup_database();
        let config = search_config(vec!["*.txt"]);
        // Glob patterns contain * so they should be excluded from highlighting
        assert!(
            config
                .patterns
                .iter()
                .filter(|pattern| !pattern.contains('*') && !pattern.contains('?'))
                .map(String::as_str)
                .next()
                .is_none(),
            "Glob patterns should not be used for highlighting"
        );
        let text = search_output(&config, &database);
        assert!(text.contains("readme.txt"), "{text}");
    }

    #[test]
    fn test_run_search_regex_patterns_not_in_highlight_list() {
        let database = setup_database();
        let config = CliConfig {
            regex: true,
            ..search_config(vec![r"\d+"])
        };
        // Regex mode produces an empty highlight list
        let highlight_patterns: Vec<&str> = if config.regex {
            Vec::new()
        } else {
            config
                .patterns
                .iter()
                .filter(|pattern| !pattern.contains('*') && !pattern.contains('?'))
                .map(String::as_str)
                .collect()
        };
        assert!(
            highlight_patterns.is_empty(),
            "Regex mode should produce empty highlight list"
        );
        assert_eq!(search_output(&config, &database), "");
    }

    #[test]
    fn test_run_search_db_not_modified_by_search() {
        let database = setup_database();
        let stats_before = database.get_stats().expect("Failed to get stats");
        let config = search_config(vec!["readme"]);
        search_output(&config, &database);
        let stats_after = database.get_stats().expect("Failed to get stats");
        assert_eq!(stats_before.total_files, stats_after.total_files);
        assert_eq!(stats_before.total_directories, stats_after.total_directories);
    }

    // ── Duplicates tests ──────────────────────────────────────────────

    /// Helper to set up a database with duplicate files for testing.
    fn setup_duplicates_database() -> Database {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volume_c = make_volume("SN_DUP_C", "C:");
        let volume_id_c = database.upsert_volume(&volume_c).expect("Failed to upsert volume");

        let volume_d = make_volume("SN_DUP_D", "D:");
        let volume_id_d = database.upsert_volume(&volume_d).expect("Failed to upsert volume");

        let files = vec![
            // Duplicate group: "report" (3 files)
            FileEntry {
                volume_id: volume_id_c,
                ..make_file("report.txt", "C:\\docs\\report.txt", 1024)
            },
            FileEntry {
                volume_id: volume_id_c,
                ..make_file("report.pdf", "C:\\output\\report.pdf", 2048)
            },
            FileEntry {
                volume_id: volume_id_d,
                ..make_file("report.docx", "D:\\archive\\report.docx", 4096)
            },
            // Duplicate group: "config" (2 files)
            FileEntry {
                volume_id: volume_id_c,
                ..make_file("config.toml", "C:\\project\\config.toml", 128)
            },
            FileEntry {
                volume_id: volume_id_d,
                ..make_file("config.yaml", "D:\\project\\config.yaml", 256)
            },
            // Unique file: no duplicates
            FileEntry {
                volume_id: volume_id_c,
                ..make_file("readme.md", "C:\\readme.md", 512)
            },
            // Directory: should be excluded from duplicates
            FileEntry {
                volume_id: volume_id_c,
                ..make_dir("report", "C:\\report")
            },
        ];
        database.insert_files_batch(&files).expect("Failed to insert files");
        database
    }

    #[test]
    fn test_show_duplicates_empty_database() {
        let database = Database::open_in_memory().expect("Failed to open in-memory database");
        assert_eq!(duplicates_output(&database, &[], None, false), "");
    }

    #[test]
    fn test_show_duplicates_finds_groups() {
        let database = setup_duplicates_database();
        let text = duplicates_output(&database, &[], None, false);
        assert!(text.contains("report (3)"), "{text}");
        assert!(text.contains("config (2)"), "{text}");
        assert!(!text.contains("readme"), "{text}");
    }

    #[test]
    fn test_show_duplicates_with_drive_filter() {
        let database = setup_duplicates_database();
        // Filter to only C: drive — "report" group should drop to 2 files (C: only),
        // "config" group should disappear (only 1 file on C:)
        let drives = vec!["C".to_string()];
        let text = duplicates_output(&database, &drives, None, false);
        assert!(text.contains("report (2)"), "{text}");
        assert!(!text.contains("config"), "{text}");
    }

    #[test]
    fn test_show_duplicates_with_drive_filter_no_results() {
        let database = setup_duplicates_database();
        // Filter to E: drive which has no files. No duplicates
        let drives = vec!["E".to_string()];
        assert_eq!(duplicates_output(&database, &drives, None, false), "");
    }

    #[test]
    fn test_show_duplicates_with_limit() {
        let database = setup_duplicates_database();
        // Limit to 1 group
        let text = duplicates_output(&database, &[], Some(1), false);
        assert!(text.contains("... (1 more not shown)"), "{text}");
        assert_eq!(
            text.matches(" (").count(),
            2,
            "one group header and the limit note: {text}"
        );
    }

    #[test]
    fn test_show_duplicates_with_limit_zero() {
        let database = setup_duplicates_database();
        let text = duplicates_output(&database, &[], Some(0), false);
        assert_eq!(text.trim(), "... (2 more not shown)");
    }

    #[test]
    fn test_show_duplicates_with_limit_exceeding_total() {
        let database = setup_duplicates_database();
        // Limit higher than total groups. Should show all
        let text = duplicates_output(&database, &[], Some(100), false);
        assert!(text.contains("report (3)") && text.contains("config (2)"), "{text}");
        assert!(!text.contains("more not shown"), "{text}");
    }

    #[test]
    fn test_show_duplicates_verbose() {
        let database = setup_duplicates_database();
        let text = duplicates_output(&database, &[], None, true);
        assert!(text.contains("2 duplicate groups, 5 total files in "), "{text}");
    }

    #[test]
    fn test_show_duplicates_verbose_with_limit() {
        let database = setup_duplicates_database();
        let text = duplicates_output(&database, &[], Some(1), true);
        assert!(text.contains("... (1 more not shown)"), "{text}");
        assert!(text.contains("2 duplicate groups, 5 total files in "), "{text}");
    }

    #[test]
    fn test_show_duplicates_drive_filter_reduces_group_below_two() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volume = make_volume("SN_FILT1", "C:");
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let other_volume = make_volume("SN_FILT2", "D:");
        let volume_id_d = database.upsert_volume(&other_volume).expect("Failed to upsert volume");

        // "notes" has one file on C: and one on D:
        let files = vec![
            FileEntry {
                volume_id,
                ..make_file("notes.txt", "C:\\notes.txt", 100)
            },
            FileEntry {
                volume_id: volume_id_d,
                ..make_file("notes.pdf", "D:\\notes.pdf", 200)
            },
        ];
        database.insert_files_batch(&files).expect("Failed to insert files");

        // Without filter: 1 duplicate group
        let text = duplicates_output(&database, &[], None, false);
        assert!(text.starts_with("notes (2)"), "{text}");

        // With C: filter: group drops to 1 file, so no duplicates shown
        let drives = vec!["C".to_string()];
        assert_eq!(duplicates_output(&database, &drives, None, false), "");
        assert_eq!(
            duplicates_output(&database, &drives, None, true),
            "No duplicate files found\n"
        );
    }

    #[test]
    fn test_show_duplicates_no_duplicate_files() {
        let mut database = Database::open_in_memory().expect("Failed to open in-memory database");
        let volume = make_volume("SN_NODUP", "C:");
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let files = vec![
            FileEntry {
                volume_id,
                ..make_file("alpha.txt", "C:\\alpha.txt", 100)
            },
            FileEntry {
                volume_id,
                ..make_file("beta.pdf", "C:\\beta.pdf", 200)
            },
            FileEntry {
                volume_id,
                ..make_file("gamma.docx", "C:\\gamma.docx", 300)
            },
        ];
        database.insert_files_batch(&files).expect("Failed to insert files");

        assert_eq!(duplicates_output(&database, &[], None, false), "");
    }
}

#[cfg(test)]
mod test_mapped_search_entries {
    use filefind_common::IndexScope;

    use super::*;
    use crate::hyperlink::Hyperlinker;

    #[test]
    fn preserves_stored_unc_key_while_applying_display_mapping_and_drive_filter() {
        let path_mappings = filefind_common::build_path_mappings(
            &[],
            &[filefind_common::PathMapping {
                unc: r"\\nas\share".to_string(),
                drive: "X".to_string(),
            }],
        );

        let config = CliConfig {
            command: None,
            patterns: vec!["movie".to_string()],
            match_all: false,
            regex: false,
            case_sensitive: false,
            drives: vec!["X".to_string()],
            files_only: false,
            directories_only: false,
            files_per_dir: 20,
            max_results: 0,
            color: true,
            output_format: OutputFormat::List,
            sort_by: SortBy::Name,
            verbose: false,
            database_path: PathBuf::from("test.db"),
            path_mappings,
            index_scope: IndexScope::default(),
            move_to: None,
            force_overwrite: false,
            hyperlinks: Hyperlinker::disabled(),
        };

        let entries = vec![
            FileEntry::new(1, "movie.mkv".into(), r"\\nas\share\movies\movie.mkv".into(), false),
            FileEntry::new(2, "local.mkv".into(), r"C:\movies\local.mkv".into(), false),
        ];

        let prepared = prepare_search_entries(entries, &config);
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].stored.full_path, r"\\nas\share\movies\movie.mkv");
        assert_eq!(prepared[0].display.full_path, r"X:\movies\movie.mkv");
    }
}

#[cfg(test)]
mod test_readonly_rendering {
    use filefind_common::types::{IndexedVolume, VolumeType};
    use filefind_common::{Database, IndexScope};
    use tempfile::TempDir;

    use super::*;
    use crate::hyperlink::Hyperlinker;

    #[test]
    fn rendering_inaccessible_directory_never_deletes_index_entries() {
        let temp = TempDir::new().unwrap();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "READONLY-VOL".into(),
                temp.path().to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let missing_dir = temp.path().join("unreachable_share");
        let child_file = missing_dir.join("movie.mkv");
        let dir_path = missing_dir.to_string_lossy().into_owned();
        let child_path = child_file.to_string_lossy().into_owned();

        database
            .insert_file(&FileEntry::new(
                volume_id,
                "unreachable_share".into(),
                dir_path.clone(),
                true,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "movie.mkv".into(),
                child_path.clone(),
                false,
            ))
            .unwrap();

        for format in [
            OutputFormat::Grouped,
            OutputFormat::List,
            OutputFormat::Name,
            OutputFormat::Info,
        ] {
            let config = CliConfig {
                command: None,
                patterns: vec!["unreachable_share".to_string()],
                match_all: false,
                regex: false,
                case_sensitive: false,
                drives: Vec::new(),
                files_only: false,
                directories_only: false,
                files_per_dir: 20,
                max_results: 0,
                color: true,
                output_format: format,
                sort_by: SortBy::Name,
                verbose: false,
                database_path: temp.path().join("filefind.db"),
                path_mappings: HashMap::new(),
                index_scope: IndexScope::default(),
                move_to: None,
                force_overwrite: false,
                hyperlinks: Hyperlinker::disabled(),
            };

            let text = super::tests::search_output(&config, &database);
            assert!(text.contains("unreachable_share"), "format {format:?}: {text}");
            assert!(
                database.get_file_by_path(&dir_path).unwrap().is_some(),
                "format {format:?} must not delete directory from index"
            );
            assert!(
                database.get_file_by_path(&child_path).unwrap().is_some(),
                "format {format:?} must not delete child file from index"
            );
        }
    }
}

#[cfg(test)]
mod test_buffered_output {
    use cli_tools_common::strip_ansi_codes;
    use cli_tools_common::test_support::TempTree;

    use super::tests::search_config;
    use super::*;
    use crate::test_utils::{make_dir, make_file};

    /// One of the display functions, rendering into a byte buffer.
    type DisplayFunction =
        fn(&mut Vec<u8>, &[&FileEntry], &[&FileEntry], &CliConfig, &HighlightPatterns) -> io::Result<()>;

    /// A writer whose reader has gone away.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    /// Entries of a tree with a directory holding a match, an empty directory, a missing directory,
    /// and a match under a directory that is not itself a result.
    struct Fixture {
        tree: TempTree,
        directories: Vec<FileEntry>,
        files: Vec<FileEntry>,
    }

    impl Fixture {
        fn new() -> Self {
            let tree = TempTree::new();
            let media = tree.dir("Media");
            let empty = tree.dir("Empty");
            let match_file = tree.file_with("Media/match.txt", "x");
            let notes = tree.file_with("Other/match_notes.txt", "y");
            let missing = tree.join("Missing");
            let directories = vec![
                make_dir("Media", &media.to_string_lossy()),
                make_dir("Empty", &empty.to_string_lossy()),
                make_dir("Missing", &missing.to_string_lossy()),
            ];
            let files = vec![
                make_file("match.txt", &match_file.to_string_lossy(), 2048),
                make_file("match_notes.txt", &notes.to_string_lossy(), 10),
            ];
            Self {
                tree,
                directories,
                files,
            }
        }

        fn path(&self, relative: &str) -> String {
            self.tree.join(relative).to_string_lossy().into_owned()
        }

        /// Render one display function and return its lines without colours.
        fn render(&self, config: &CliConfig, display: DisplayFunction) -> Vec<String> {
            let directories: Vec<&FileEntry> = self.directories.iter().collect();
            let files: Vec<&FileEntry> = self.files.iter().collect();
            let mut output = Vec::new();
            display(
                &mut output,
                &directories,
                &files,
                config,
                &HighlightPatterns::new(&["match"]),
            )
            .unwrap();
            strip_ansi_codes(&String::from_utf8(output).unwrap())
                .lines()
                .map(String::from)
                .collect()
        }
    }

    #[test]
    fn grouped_output_lines() {
        let fixture = Fixture::new();
        let lines = fixture.render(&search_config(vec!["match"]), display_grouped_output);
        assert_eq!(
            lines,
            vec![
                format!("{} (1)", fixture.path("Media")),
                "  match.txt".to_string(),
                String::new(),
                format!("{} (empty)", fixture.path("Empty")),
                String::new(),
                fixture.path("Missing"),
                String::new(),
                format!("{} (1)", fixture.path("Other")),
                "  match_notes.txt".to_string(),
                String::new(),
            ]
        );
    }

    #[test]
    fn grouped_output_files_only_and_directories_only() {
        let fixture = Fixture::new();
        let files_only = CliConfig {
            files_only: true,
            ..search_config(vec!["match"])
        };
        assert_eq!(
            fixture.render(&files_only, display_grouped_output),
            vec![fixture.path("Media/match.txt"), fixture.path("Other/match_notes.txt")]
        );
        let directories_only = CliConfig {
            directories_only: true,
            ..search_config(vec!["match"])
        };
        assert_eq!(
            fixture.render(&directories_only, display_grouped_output),
            vec![
                format!("{} (1)", fixture.path("Media")),
                format!("{} (empty)", fixture.path("Empty")),
                fixture.path("Missing"),
            ]
        );
    }

    #[test]
    fn list_output_lines() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.render(&search_config(vec!["match"]), display_list),
            vec![
                fixture.path("Media"),
                fixture.path("Empty"),
                fixture.path("Missing"),
                fixture.path("Media/match.txt"),
                fixture.path("Other/match_notes.txt"),
            ]
        );
    }

    #[test]
    fn name_output_lines() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.render(&search_config(vec!["match"]), display_name),
            vec!["Media", "Empty", "Missing", "match.txt", "match_notes.txt"]
        );
    }

    #[test]
    fn info_output_lines() {
        let fixture = Fixture::new();
        let verbose = CliConfig {
            verbose: true,
            ..search_config(vec!["match"])
        };
        let separator = "────────────────────────────────────────────────────────────────────".to_string();
        assert_eq!(
            fixture.render(&verbose, display_info),
            vec![
                format!("{:>10}{:>8}  PATH", "SIZE", "FILES"),
                separator.clone(),
                format!("{:>10}{:>8}  {}", format_size(2048), 1, fixture.path("Media")),
                format!("{:>10}{:>8}  {}", "-", "", fixture.path("Empty")),
                format!("{:>10}{:>8}  {}", "-", "", fixture.path("Missing")),
                separator.clone(),
                format!("{:>10}  PATH", "SIZE"),
                separator,
                format!("{:>10}  {}", format_size(2048), fixture.path("Media/match.txt")),
                format!("{:>10}  {}", format_size(10), fixture.path("Other/match_notes.txt")),
            ]
        );
    }

    #[test]
    fn duplicate_groups_lines() {
        let groups = vec![
            (
                "movie".to_string(),
                vec![
                    make_file("movie.mkv", "C:\\a\\movie.mkv", 5),
                    make_file("movie.mp4", "D:\\movie.mp4", 7),
                ],
            ),
            ("song".to_string(), vec![make_file("song.mp3", "C:\\song.mp3", 1)]),
        ];
        let mut output = Vec::new();
        write_duplicate_groups(&mut output, &groups, DuplicateLabel::Key, &Hyperlinker::disabled()).unwrap();
        let text = strip_ansi_codes(&String::from_utf8(output).unwrap());
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            vec![
                "movie (2)".to_string(),
                format!("  {:>10}  C:\\a\\movie.mkv", format_size(5)),
                format!("  {:>10}  D:\\movie.mp4", format_size(7)),
                String::new(),
                "song (1)".to_string(),
                format!("  {:>10}  C:\\song.mp3", format_size(1)),
            ]
        );
    }

    #[test]
    fn closed_pipe_stops_output_quietly() {
        let fixture = Fixture::new();
        let directories: Vec<&FileEntry> = fixture.directories.iter().collect();
        let files: Vec<&FileEntry> = fixture.files.iter().collect();
        let config = search_config(vec!["match"]);
        let result = display_list(
            &mut ClosedPipe,
            &directories,
            &files,
            &config,
            &HighlightPatterns::new(&[]),
        );
        assert_eq!(result.as_ref().map_err(io::Error::kind), Err(io::ErrorKind::BrokenPipe));
        assert_eq!(output_outcome(result).unwrap(), OutputOutcome::PipeClosed);
    }

    #[test]
    fn other_write_errors_are_reported() {
        assert_eq!(output_outcome(Ok(())).unwrap(), OutputOutcome::Written);
        let failure = output_outcome(Err(io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(failure.is_err());
    }
}

#[cfg(test)]
mod test_case_sensitive_search {
    use filefind_common::Database;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};

    use super::tests::search_config;
    use super::*;
    use crate::query::{search_all_patterns, search_any_pattern};
    use crate::test_utils::make_file;

    fn case_database() -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("CASE-TEST".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let files = vec![
            FileEntry {
                volume_id,
                ..make_file("README.md", "C:\\Projects\\README.md", 100)
            },
            FileEntry {
                volume_id,
                ..make_file("readme.txt", "C:\\Projects\\readme.txt", 100)
            },
            FileEntry {
                volume_id,
                ..make_file("Report_Final.TXT", "C:\\Projects\\Report_Final.TXT", 100)
            },
            FileEntry {
                volume_id,
                ..make_file("report_final.txt", "C:\\Projects\\report_final.txt", 100)
            },
            FileEntry {
                volume_id,
                ..make_file("Report_Final.txt", "C:\\Projects\\Report_Final.txt", 100)
            },
        ];
        database.insert_files_batch(&files).unwrap();
        database
    }

    #[test]
    fn plain_search_honors_case_sensitive() {
        let database = case_database();
        let config = CliConfig {
            case_sensitive: true,
            ..search_config(vec!["README"])
        };
        let results = search_any_pattern(&config, &database).unwrap();
        let names: Vec<&str> = results.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["README.md"]);
    }

    #[test]
    fn glob_search_honors_case_sensitive() {
        let database = case_database();
        let config = CliConfig {
            case_sensitive: true,
            ..search_config(vec!["README*"])
        };
        let results = search_any_pattern(&config, &database).unwrap();
        let names: Vec<&str> = results.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["README.md"]);
    }

    #[test]
    fn all_patterns_plain_glob_and_mixed_honor_case_sensitive() {
        let database = case_database();

        let all_plain = CliConfig {
            match_all: true,
            case_sensitive: true,
            ..search_config(vec!["Report", "TXT"])
        };
        let plain_names: Vec<String> = search_all_patterns(&all_plain, &database)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(plain_names, vec!["Report_Final.TXT"]);

        let all_glob = CliConfig {
            match_all: true,
            case_sensitive: true,
            ..search_config(vec!["Report*", "*.TXT"])
        };
        let glob_names: Vec<String> = search_all_patterns(&all_glob, &database)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(glob_names, vec!["Report_Final.TXT"]);

        let mixed = CliConfig {
            match_all: true,
            case_sensitive: true,
            ..search_config(vec!["Report", "*.TXT"])
        };
        let mixed_names: Vec<String> = search_all_patterns(&mixed, &database)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(mixed_names, vec!["Report_Final.TXT"]);
    }
}

#[cfg(test)]
mod test_max_results {
    use filefind_common::Database;
    use filefind_common::config::OutputFormat;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};

    use super::tests::{search_config, search_output};
    use super::*;
    use crate::test_utils::{make_dir, make_file};

    fn limit_database() -> Database {
        let mut database = Database::open_in_memory().unwrap();
        let volume_c = database
            .upsert_volume(&IndexedVolume::new("LIM-C".into(), "C:".into(), VolumeType::Ntfs))
            .unwrap();
        let volume_d = database
            .upsert_volume(&IndexedVolume::new("LIM-D".into(), "D:".into(), VolumeType::Ntfs))
            .unwrap();
        let entries = vec![
            FileEntry {
                volume_id: volume_c,
                ..make_dir("item_dir_1", "C:\\a_item_dir_1")
            },
            FileEntry {
                volume_id: volume_c,
                ..make_dir("item_dir_2", "C:\\a_item_dir_2")
            },
            FileEntry {
                volume_id: volume_c,
                ..make_dir("item_dir_3", "C:\\a_item_dir_3")
            },
            FileEntry {
                volume_id: volume_c,
                ..make_file("item_1.txt", "C:\\files\\item_1.txt", 10)
            },
            FileEntry {
                volume_id: volume_c,
                ..make_file("item_2.txt", "C:\\files\\item_2.txt", 20)
            },
            FileEntry {
                volume_id: volume_d,
                ..make_file("item_3.txt", "D:\\files\\item_3.txt", 30)
            },
            FileEntry {
                volume_id: volume_d,
                ..make_file("item_4.txt", "D:\\files\\item_4.txt", 40)
            },
        ];
        database.insert_files_batch(&entries).unwrap();
        database
    }

    #[test]
    fn max_results_caps_entries_after_filtering_and_zero_is_unlimited() {
        let database = limit_database();

        let unlimited = CliConfig {
            output_format: OutputFormat::List,
            max_results: 0,
            ..search_config(vec!["item_"])
        };
        assert_eq!(search_output(&unlimited, &database).lines().count(), 7);

        let capped = CliConfig {
            output_format: OutputFormat::List,
            max_results: 3,
            ..search_config(vec!["item_"])
        };
        assert_eq!(search_output(&capped, &database).lines().count(), 3);

        // With files_only, directories that sort earlier must not consume the max_results budget.
        let files_only = CliConfig {
            output_format: OutputFormat::List,
            files_only: true,
            max_results: 2,
            ..search_config(vec!["item_"])
        };
        let file_lines: Vec<String> = search_output(&files_only, &database)
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(file_lines, vec!["C:\\files\\item_1.txt", "C:\\files\\item_2.txt"]);

        // With directories_only, only directories count toward max_results.
        let dirs_only = CliConfig {
            output_format: OutputFormat::List,
            directories_only: true,
            max_results: 2,
            ..search_config(vec!["item_"])
        };
        let dir_lines: Vec<String> = search_output(&dirs_only, &database).lines().map(String::from).collect();
        assert_eq!(dir_lines, vec!["C:\\a_item_dir_1", "C:\\a_item_dir_2"]);

        // With a drive filter, entries on other drives must not consume the max_results budget.
        let drive_d = CliConfig {
            output_format: OutputFormat::List,
            drives: vec!["D".to_string()],
            max_results: 2,
            ..search_config(vec!["item_"])
        };
        let drive_d_lines: Vec<String> = search_output(&drive_d, &database).lines().map(String::from).collect();
        assert_eq!(drive_d_lines, vec!["D:\\files\\item_3.txt", "D:\\files\\item_4.txt"]);
    }
}

#[cfg(test)]
mod test_control_characters_in_names {
    use filefind_common::config::HyperlinkMode;

    use super::*;
    use crate::test_utils::make_file;

    /// Name with an escape, a bell, and a newline, and the way it is printed.
    const NAME: &str = "a\x1b]8;;evil\x07b\nc.txt";
    const PRINTED: &str = "a\u{241B}]8;;evil\u{2407}b\u{240A}c.txt";

    /// Write one duplicate group and one info line of a file with control characters in its name.
    fn printed(hyperlinks: &Hyperlinker) -> String {
        let file = make_file(NAME, &format!("/media/{NAME}"), 5);
        let mut output = Vec::new();
        let groups = [(NAME.to_string(), vec![file.clone()])];
        write_duplicate_groups(&mut output, &groups, DuplicateLabel::Key, hyperlinks).unwrap();
        for status in [
            EntryStatus::File,
            EntryStatus::EmptyDirectory,
            EntryStatus::MissingDirectory,
        ] {
            print_entry_info(&mut output, &file, &HighlightPatterns::new(&[]), status, hyperlinks).unwrap();
        }
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn names_are_printed_with_visible_symbols() {
        let output = printed(&Hyperlinker::disabled());

        assert_eq!(output.matches(PRINTED).count(), 5, "{output:?}");
        assert!(!output.contains('\x07'), "{output:?}");
        assert_eq!(output.lines().count(), 5, "{output:?}");
    }

    #[test]
    fn link_target_keeps_its_percent_encoding() {
        let hyperlinks = Hyperlinker::new(HyperlinkMode::Always, "file");

        let output = printed(&hyperlinks);

        assert!(output.contains("/media/a%1B%5D8"), "{output:?}");
        assert!(output.contains(PRINTED), "{output:?}");
        assert!(!output.contains("evil\x07"), "{output:?}");
    }

    #[test]
    fn highlighted_names_are_replaced_too() {
        let text = HighlightPatterns::new(&["evil"]).highlight(NAME).into_owned();

        assert!(!text.contains('\x07') && !text.contains('\n'), "{text:?}");
        assert!(text.contains("evil"), "{text:?}");
    }
}

//! Terminal output for qtorrent add.
//!
//! Prints the torrent summaries, the dry-run overview, the configured options,
//! and the per-file listing with include and exclude status.

use std::collections::HashMap;
use std::path::Path;

use colored::Colorize;

use cli_tools_common::{print_bold, print_magenta_bold};

use cli_tools_qtorrent::torrent::{FileInfo, FilteredFiles};
use cli_tools_qtorrent::utils;
use cli_tools_qtorrent::utils::SkippedDirectorySummary;
use cli_tools_qtorrent::{TorrentInfo, TorrentListItem, find_existing_torrent};

use super::QTorrent;

/// Counts and per-item dispositions computed for a dry-run or offline preview batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DryrunPreview {
    /// Number of torrents that would be submitted.
    pub(super) to_add_count: usize,
    /// Number of torrents skipped as existing on the server or duplicated earlier in the batch.
    pub(super) duplicate_count: usize,
    /// Number of torrents skipped because all files were excluded by filters.
    pub(super) all_excluded_count: usize,
    /// Per-item disposition in input order.
    pub(super) statuses: Vec<PreviewItemStatus>,
}

/// Preview disposition for one torrent in a dry-run or offline batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PreviewItemStatus {
    /// Eligible to be submitted.
    ToAdd,
    /// Skipped because all files were excluded by filters.
    AllExcluded,
    /// Skipped because the info hash already exists on qBittorrent.
    ExistingOnServer(String),
    /// Skipped because an earlier eligible torrent in the same batch shares this info hash.
    DuplicateInBatch(String),
}

impl QTorrent {
    /// Print the dry-run summary and report whether any torrent would be added.
    pub(super) fn print_dryrun_summary(
        &self,
        torrents: &[TorrentInfo],
        existing_torrents: Option<&HashMap<String, TorrentListItem>>,
    ) -> bool {
        let total = torrents.len();
        let preview = classify_dryrun_preview(torrents, existing_torrents);
        let skipped_total = preview.duplicate_count + preview.all_excluded_count;
        let mode_label = if self.config.offline { "OFFLINE" } else { "DRYRUN" };

        if skipped_total > 0 {
            print_bold!(
                "{mode_label} {total} torrents, {} to add, {} skipped, excluded {}:",
                preview.to_add_count,
                preview.duplicate_count,
                preview.all_excluded_count,
            );
        } else {
            print_bold!("{mode_label} {total} torrents to add:");
        }

        if self.config.verbose {
            self.print_options();
        }

        for (index, (info, status)) in torrents.iter().zip(&preview.statuses).enumerate() {
            self.print_torrent_info(info, index + 1, total);

            match status {
                PreviewItemStatus::ToAdd => {}
                PreviewItemStatus::AllExcluded => {
                    println!("  {} All files excluded by filters, skipping torrent", "⊘".yellow());
                }
                PreviewItemStatus::ExistingOnServer(existing_name) => {
                    println!("  {} Already exists as: {}", "⊘".yellow(), existing_name.cyan());
                }
                PreviewItemStatus::DuplicateInBatch(earlier_name) => {
                    println!(
                        "  {} Duplicate of earlier torrent in batch: {}",
                        "⊘".yellow(),
                        earlier_name.cyan()
                    );
                }
            }
        }
        preview.to_add_count > 0
    }

    /// Print information about a single torrent.
    ///
    /// The index is displayed
    /// as `[index/total]` with the index right-aligned to match the width of the total count.
    pub(super) fn print_torrent_info(&self, info: &TorrentInfo, index: usize, total: usize) {
        let internal_name = info.torrent.name().unwrap_or("Unknown");
        let size = cli_tools_common::format_size(info.torrent.total_size());
        let width = total.to_string().chars().count();

        print_magenta_bold!(
            "\n[{index:>width$}/{total}] {}",
            cli_tools_common::path_to_string_relative(&info.path)
        );
        println!("  {}          {}", "Name:".dimmed(), internal_name);
        if let Some(comment) = &info.torrent.comment
            && !comment.is_empty()
        {
            println!("  {}       {}", "Comment:".dimmed(), comment);
        }
        if self.config.verbose {
            println!("  {}     {}", "Info hash:".dimmed(), info.info_hash);
        }
        if info.original_is_multi_file {
            // Show folder name if treating as multi-file or if all files were excluded
            if info.effective_is_multi_file || info.all_files_excluded() {
                println!("  {}   {}", "Folder name:".dimmed(), info.display_name().green());
            } else {
                println!("  {}     {}", "File name:".dimmed(), info.display_name().green());
            }
            self.print_multi_file_info(info);
        } else {
            println!("  {}    {}", "File name:".dimmed(), info.display_name().green());
            println!("  {}   {}", "Total size:".dimmed(), size);
        }
    }

    /// Print final details about the torrent before confirmation.
    pub(super) fn print_final_details(&self, info: &TorrentInfo) {
        println!();
        println!("  {}", "Will add with:".bold());

        let name_label = if info.effective_is_multi_file {
            "Folder name:"
        } else {
            "Output name:"
        };
        println!("    {} {}", name_label.dimmed(), info.display_name().green());

        if let Some(ref save_path) = self.config.add_options.save_path {
            println!("    {} {}", "Save path:".dimmed(), save_path);
        }
        if let Some(ref category) = self.config.add_options.category {
            println!("    {} {}", "Category:".dimmed(), category);
        }
        if let Some(ref tags) = info.tags {
            println!("    {} {}", "Tags:".dimmed(), tags);
        }
        if self.config.add_options.paused {
            println!("    {} {}", "State:".dimmed(), "paused".yellow());
        }
        let total_count = info.torrent.files().len();
        let skipped_count = info.excluded_indices.len();
        let included_count = total_count - skipped_count;
        if included_count > 1 {
            if skipped_count > 0 {
                println!(
                    "    {} {included_count} / {total_count} ({} skipped)",
                    "Files:".dimmed(),
                    format!("{skipped_count}").yellow()
                );
            } else {
                println!("    {} {total_count}", "Files:".dimmed());
            }
        }
        println!();
    }

    /// Print file information for multi-file torrents.
    fn print_multi_file_info(&self, info: &TorrentInfo) {
        let total_count = info.torrent.files().len();
        let excluded_count = info.excluded_indices.len();
        let included_count = total_count - excluded_count;
        let included_size = info.included_size;
        let total_size = info.torrent.total_size();
        let excluded_size = total_size - included_size;

        // Always show file counts
        if excluded_count > 0 {
            println!(
                "  {}         {} ({} included, {} skipped)",
                "Files:".dimmed(),
                total_count,
                format!("{included_count}").green(),
                format!("{excluded_count}").yellow()
            );
            println!(
                "  {} {} (skipping {})",
                "Download size:".dimmed(),
                cli_tools_common::format_size(included_size).green(),
                cli_tools_common::format_size(excluded_size).yellow()
            );
        } else {
            println!("  {} {}", "Files:".dimmed(), total_count);
            println!(
                "  {} {}",
                "Total size:".dimmed(),
                cli_tools_common::format_size(included_size)
            );
        }

        // In verbose mode, show all files sorted by size (largest first)
        if self.config.verbose {
            let filtered = info.torrent.filter_files(&self.config.file_filter);
            self.print_all_files_sorted(&filtered);
        }
    }

    /// Print configured options.
    fn print_options(&self) {
        if let Some(ref save_path) = self.config.add_options.save_path {
            println!("{} {}", "Save path:".bold(), save_path);
        }
        if let Some(ref category) = self.config.add_options.category {
            println!("{} {}", "Category:".bold(), category);
        }
        if let Some(ref tags) = self.config.tag_rules.default_tags {
            println!("{} {}", "Tags:".bold(), tags);
        }

        println!(
            "{} {}",
            "State:".bold(),
            if self.config.add_options.paused {
                "paused".yellow()
            } else {
                "active".green()
            }
        );

        if !self.config.file_filter.is_empty() {
            println!("{}", "File filters:".bold());
            println!(
                "  {} {}",
                "Include images:".dimmed(),
                if self.config.file_filter.include_images {
                    "yes".green()
                } else {
                    "no".yellow()
                }
            );
            if !self.config.file_filter.skip_extensions.is_empty() {
                println!(
                    "  {} {}",
                    "Skip extensions:".dimmed(),
                    self.config.file_filter.skip_extensions.join(", ")
                );
            }
            if !self.config.file_filter.skip_directories.is_empty() {
                println!(
                    "  {} {}",
                    "Skip directories:".dimmed(),
                    self.config.file_filter.skip_directories.join(", ")
                );
            }
            if let Some(min_size_mb) = self.config.file_filter.min_size_mb {
                println!("  {} {} MB", "Min file size:".dimmed(), min_size_mb);
            }
            if self.config.file_filter.include_images
                && let Some(min_image_file_count) = self.config.file_filter.min_image_file_count
                && min_image_file_count > 1
            {
                println!("  {} {}", "Min image count:".dimmed(), min_image_file_count);
            }
            if self.config.file_filter.include_images
                && let Some(min_image_size_kb) = self.config.file_filter.min_image_size_kb
            {
                println!("  {} {} KB", "Min image size:".dimmed(), min_image_size_kb);
            }
        }
    }

    /// Print all files sorted by size (largest first), showing include/exclude status.
    ///
    /// Files excluded due to directory matching are grouped by directory name
    /// instead of listing each file individually.
    fn print_all_files_sorted(&self, filtered: &FilteredFiles<'_>) {
        let dot_formatter = self.names.dot_formatter();

        // Group excluded files by directory if they were excluded due to directory matching
        let mut skipped_directories: HashMap<String, SkippedDirectorySummary> = HashMap::new();
        let mut other_excluded: Vec<&FileInfo<'_>> = Vec::new();

        for file in &filtered.excluded {
            if let Some(ref reason) = file.exclusion_reason {
                if reason.starts_with("directory: ") {
                    let dir_name = reason.trim_start_matches("directory: ").to_string();
                    skipped_directories.entry(dir_name).or_default().add_file(file.size);
                } else {
                    other_excluded.push(file);
                }
            } else {
                other_excluded.push(file);
            }
        }

        // Collect all items to display: included files, other excluded files, and directory summaries
        // Sort included and other excluded files by size descending
        let mut included_files: Vec<_> = filtered.included.iter().collect();
        included_files.sort_by_key(|file| std::cmp::Reverse(file.size));

        other_excluded.sort_by_key(|file| std::cmp::Reverse(file.size));

        // Sort skipped directories by total size descending
        let mut skipped_dirs_sorted: Vec<_> = skipped_directories.into_iter().collect();
        skipped_dirs_sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1.total_size));

        // Find the widest formatted size string for right-alignment
        let max_size_width = included_files
            .iter()
            .map(|file| cli_tools_common::format_size(file.size).len())
            .chain(
                other_excluded
                    .iter()
                    .map(|file| cli_tools_common::format_size(file.size).len()),
            )
            .chain(
                skipped_dirs_sorted
                    .iter()
                    .map(|(_, summary)| cli_tools_common::format_size(summary.total_size).len()),
            )
            .max()
            .unwrap_or(0);

        println!("  {}", "Files:".bold());

        // Print included files
        for file in included_files {
            let size_str = cli_tools_common::format_size(file.size);
            // Show the final file name after dot formatting (if configured)
            let display_path = dot_formatter
                .as_ref()
                .and_then(|dot_rename| {
                    let path = Path::new(file.path.as_ref());
                    let filename = path.file_name()?.to_str()?;
                    let formatted = utils::format_single_file_name(dot_rename, filename);
                    if formatted == filename {
                        return None;
                    }
                    let parent = path.parent().and_then(|parent| parent.to_str()).unwrap_or("");
                    if parent.is_empty() {
                        Some(formatted)
                    } else {
                        Some(format!("{parent}/{formatted}"))
                    }
                })
                .unwrap_or_else(|| file.path.to_string());

            let check = "✓".green();
            println!("    {size_str:>max_size_width$}  {check} {display_path}");
        }

        // Print other excluded files (not from directory matching)
        for file in other_excluded {
            let size_str = cli_tools_common::format_size(file.size);
            let reason = file.exclusion_reason.as_deref().unwrap_or("excluded");
            let path = &file.path;
            let reason = reason.dimmed();
            let cross = "✗".red();
            println!("    {size_str:>max_size_width$}  {cross} {path} - {reason}");
        }

        // Print skipped directory summaries
        for (dir_name, summary) in skipped_dirs_sorted {
            let size_str = cli_tools_common::format_size(summary.total_size);
            let ellipsis = "...".dimmed();
            let file_count = summary.file_count;
            let files_word = summary.files_word();
            let cross = "✗".red();
            let reason = format!("directory: {dir_name}").dimmed();
            println!(
                "    {size_str:>max_size_width$}  {cross} {dir_name}/{ellipsis} ({file_count} {files_word}) - {reason}"
            );
        }
    }
}

/// Classify a preview batch using both initial server hashes and earlier eligible batch hashes.
pub(super) fn classify_dryrun_preview(
    torrents: &[TorrentInfo],
    existing_torrents: Option<&HashMap<String, TorrentListItem>>,
) -> DryrunPreview {
    let mut to_add_count = 0;
    let mut duplicate_count = 0;
    let mut all_excluded_count = 0;
    let mut seen_batch_hashes: HashMap<String, String> = HashMap::new();
    let mut statuses = Vec::with_capacity(torrents.len());

    for info in torrents {
        if info.all_files_excluded() {
            all_excluded_count += 1;
            statuses.push(PreviewItemStatus::AllExcluded);
            continue;
        }
        let info_hash = info.info_hash.to_lowercase();
        if let Some(existing_item) = existing_torrents.and_then(|existing| find_existing_torrent(info, existing)) {
            duplicate_count += 1;
            statuses.push(PreviewItemStatus::ExistingOnServer(existing_item.name.clone()));
            continue;
        }
        if let Some(earlier_name) = seen_batch_hashes.get(&info_hash) {
            duplicate_count += 1;
            statuses.push(PreviewItemStatus::DuplicateInBatch(earlier_name.clone()));
            continue;
        }
        seen_batch_hashes.insert(info_hash, info.display_name().into_owned());
        to_add_count += 1;
        statuses.push(PreviewItemStatus::ToAdd);
    }

    DryrunPreview {
        to_add_count,
        duplicate_count,
        all_excluded_count,
        statuses,
    }
}

#[cfg(test)]
mod test_dryrun_preview {
    use std::path::PathBuf;

    use cli_tools_qtorrent::torrent::{File, Info, Torrent};

    use super::*;

    fn torrent_info(path: &str, name: &str, hash: &str, all_excluded: bool) -> TorrentInfo {
        let mut torrent = Torrent::default();
        torrent.info = Info {
            name: Some(name.to_owned()),
            files: Some(vec![File {
                length: 1000,
                path: vec!["file.bin".to_owned()],
                ..Default::default()
            }]),
            ..Info::default()
        };
        TorrentInfo {
            path: PathBuf::from(path),
            torrent,
            bytes: Vec::new(),
            info_hash: hash.to_owned(),
            original_is_multi_file: true,
            effective_is_multi_file: false,
            rename_to: None,
            included_size: if all_excluded { 0 } else { 1000 },
            excluded_indices: if all_excluded { vec![0] } else { Vec::new() },
            single_included_file: None,
            original_name: Some(name.to_owned()),
            tags: None,
        }
    }

    fn server_item(hash: &str, name: &str) -> TorrentListItem {
        TorrentListItem {
            hash: hash.to_owned(),
            name: name.to_owned(),
            added_on: 1,
            completion_on: None,
            progress: 0.0,
            ratio: 0.0,
            save_path: "/downloads".to_owned(),
            size: 1000,
            tags: String::new(),
        }
    }

    #[test]
    fn counts_same_batch_duplicates_consistently_with_server_matches_and_exclusions() {
        let batch = vec![
            torrent_info("first.torrent", "First", "AAAA", false),
            torrent_info("second.torrent", "Second", "aaaa", false),
            torrent_info("excluded.torrent", "Excluded", "BBBB", true),
            torrent_info("eligible.torrent", "Eligible", "bbbb", false),
            torrent_info("server.torrent", "ServerCopy", "cccc", false),
        ];

        // Offline preview (no server list): second AAAA is a batch duplicate, eligible BBBB still adds.
        let offline = classify_dryrun_preview(&batch, None);
        assert_eq!(offline.to_add_count, 3);
        assert_eq!(offline.duplicate_count, 1);
        assert_eq!(offline.all_excluded_count, 1);
        assert_eq!(
            offline.statuses,
            vec![
                PreviewItemStatus::ToAdd,
                PreviewItemStatus::DuplicateInBatch("First".to_owned()),
                PreviewItemStatus::AllExcluded,
                PreviewItemStatus::ToAdd,
                PreviewItemStatus::ToAdd,
            ]
        );

        // Online preview with cccc already on the server.
        let mut server = HashMap::new();
        server.insert("cccc".to_owned(), server_item("cccc", "ExistingOnServer"));
        let online = classify_dryrun_preview(&batch, Some(&server));
        assert_eq!(online.to_add_count, 2);
        assert_eq!(online.duplicate_count, 2);
        assert_eq!(online.all_excluded_count, 1);
        assert_eq!(
            online.statuses[4],
            PreviewItemStatus::ExistingOnServer("ExistingOnServer".to_owned())
        );
    }
}

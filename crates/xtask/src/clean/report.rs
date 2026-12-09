//! Human-readable reporting for `xtask clean`, `cache-check`, and `cache-clean`.
//!
//! Renders grouped Project and Global cache breakdowns sorted by reclaimable size,
//! optional skipped-target diagnostics for `--verbose`, warning-only output for `--quiet`,
//! post-cleanup freed-space totals, and concise summaries for built-in task logs and notes.

use std::io::{self, Write};
use std::path::Path;

use cli_tools_common::{available_disk_space, count_label, format_size, path_to_slash_string};

use super::config::{CleanOptions, CleanTargetScope};
use super::detectors::SkipReason;
use super::executor::CleanSummary;
use super::scanner::{ScanReport, ScannedTarget};
use crate::ui::StylePalette;

/// Write the scan breakdown, totals, free disk space, and warnings to `writer`.
///
/// In `--quiet` mode only warning lines are emitted, leaving output empty when all caches are within thresholds.
///
/// # Errors
///
/// Returns an I/O error if writing to `writer` fails.
pub fn write_scan_report(
    writer: &mut impl Write,
    report: &ScanReport,
    options: &CleanOptions,
    palette: &StylePalette,
    display_root: Option<&Path>,
) -> io::Result<()> {
    if options.quiet {
        for warning in &report.warnings {
            writeln!(
                writer,
                "{}",
                palette.skip.apply_to(format!("Warning: {}", warning.message))
            )?;
        }
        return Ok(());
    }

    let project_entries: Vec<&ScannedTarget> = report
        .entries
        .iter()
        .filter(|entry| entry.target.scope == CleanTargetScope::Project)
        .collect();
    let global_entries: Vec<&ScannedTarget> = report
        .entries
        .iter()
        .filter(|entry| entry.target.scope == CleanTargetScope::Global)
        .collect();

    let mut wrote_section = if project_entries.is_empty() {
        false
    } else {
        write_section(
            writer,
            "Project build directories:",
            &project_entries,
            palette,
            display_root,
        )?;
        true
    };
    if !global_entries.is_empty() {
        if wrote_section {
            writeln!(writer)?;
        }
        write_section(writer, "Global caches:", &global_entries, palette, display_root)?;
        wrote_section = true;
    }

    if options.verbose && !report.skipped.is_empty() {
        if wrote_section {
            writeln!(writer)?;
        }
        write_skipped_section(writer, &report.skipped, palette, display_root)?;
        wrote_section = true;
    }

    if wrote_section {
        writeln!(writer)?;
    }

    write_totals_and_warnings(writer, report, options, palette, display_root)
}

/// Write the post-cleanup freed-space summary and any per-target errors to `writer`.
///
/// # Errors
///
/// Returns an I/O error if writing to `writer` fails.
pub fn write_execution_summary(
    writer: &mut impl Write,
    summary: &CleanSummary,
    palette: &StylePalette,
) -> io::Result<()> {
    if summary.cancelled {
        writeln!(writer, "Cancelled: no files were deleted.")?;
        return Ok(());
    }

    let targets_text = count_label(summary.cleaned_targets, "target", "targets");
    let freed_line = if summary.preserved_executables > 0 {
        let binaries = count_label(summary.preserved_executables, "executable", "executables");
        format!(
            "Freed {} across {targets_text} (preserved {binaries}).",
            format_size(summary.freed_bytes)
        )
    } else {
        format!("Freed {} across {targets_text}.", format_size(summary.freed_bytes))
    };
    writeln!(writer, "{}", palette.pass.apply_to(freed_line))?;

    for error in &summary.errors {
        writeln!(
            writer,
            "{}",
            palette.fail.apply_to(format!(
                "Error cleaning {} ({}): {}",
                error.label,
                path_to_slash_string(&error.path),
                error.message
            ))
        )?;
    }

    Ok(())
}

/// Format a concise one-line summary for `cache-check` task logs and notes.
#[must_use]
pub fn format_builtin_check_summary(report: &ScanReport) -> String {
    if report.entries.is_empty() {
        return format!(
            "Cache check: 0 B reclaimable (scanned {})",
            format_size(report.total_bytes)
        );
    }
    let count = count_label(report.entries.len(), "target", "targets");
    format!(
        "Cache check: {} reclaimable across {count} (total scanned: {})",
        format_size(report.reclaimable_bytes),
        format_size(report.total_bytes)
    )
}

/// Format a [`SkipReason`] for human-readable `--verbose` output.
#[must_use]
pub fn format_skip_reason(reason: &SkipReason) -> String {
    match reason {
        SkipReason::ReadOnlyFilesystem => "read-only filesystem".to_owned(),
        SkipReason::NewerThanDays { days } => {
            format!(
                "modified within the last {}",
                count_label(*days as usize, "day", "days")
            )
        }
        SkipReason::BelowMinSize { bytes, min_size } => {
            format!("{} is below min size {}", format_size(*bytes), format_size(*min_size))
        }
        SkipReason::Empty => "empty".to_owned(),
        SkipReason::InSourceBuild => "in-source CMake build".to_owned(),
        SkipReason::UnsafePath(message) => format!("unsafe path: {message}"),
        SkipReason::Unreadable(message) => format!("unreadable: {message}"),
    }
}

/// Write the verbose skipped-targets list.
fn write_skipped_section(
    writer: &mut impl Write,
    skipped: &[super::detectors::SkippedTarget],
    palette: &StylePalette,
    display_root: Option<&Path>,
) -> io::Result<()> {
    writeln!(writer, "{}", palette.dim.apply_to("Skipped:"))?;
    for item in skipped {
        let display_path = format_display_path(&item.path, display_root);
        writeln!(
            writer,
            "  {}  {} ({})",
            item.label,
            palette.dim.apply_to(display_path),
            format_skip_reason(&item.reason)
        )?;
    }
    Ok(())
}

/// Write totals, available disk space, dry-run notice, and threshold warnings.
fn write_totals_and_warnings(
    writer: &mut impl Write,
    report: &ScanReport,
    options: &CleanOptions,
    palette: &StylePalette,
    display_root: Option<&Path>,
) -> io::Result<()> {
    if report.entries.is_empty() {
        if report.total_bytes > 0 {
            writeln!(
                writer,
                "No cleanable caches matched (scanned {}).",
                format_size(report.total_bytes)
            )?;
        } else {
            writeln!(writer, "No cleanable caches found.")?;
        }
    } else {
        let count = count_label(report.entries.len(), "target", "targets");
        let summary_line = if report.total_bytes > report.reclaimable_bytes {
            format!(
                "Reclaimable: {} across {count} (total scanned: {})",
                format_size(report.reclaimable_bytes),
                format_size(report.total_bytes)
            )
        } else {
            format!("Reclaimable: {} across {count}", format_size(report.reclaimable_bytes))
        };
        writeln!(writer, "{}", palette.info.apply_to(summary_line))?;
    }

    if let Some(free_space) = disk_space_for_report(report, display_root) {
        writeln!(
            writer,
            "{}",
            palette
                .dim
                .apply_to(format!("Available disk space: {}", format_size(free_space)))
        )?;
    }

    if options.dry_run {
        writeln!(writer, "{}", palette.dry.apply_to("Dry run: no files were deleted."))?;
    }

    for warning in &report.warnings {
        writeln!(
            writer,
            "{}",
            palette.skip.apply_to(format!("Warning: {}", warning.message))
        )?;
    }

    Ok(())
}

/// Write one grouped section (`Project` or `Global`) with aligned size columns.
fn write_section(
    writer: &mut impl Write,
    heading: &str,
    entries: &[&ScannedTarget],
    palette: &StylePalette,
    display_root: Option<&Path>,
) -> io::Result<()> {
    writeln!(writer, "{}", palette.info.apply_to(heading))?;
    let formatted_sizes: Vec<String> = entries
        .iter()
        .map(|entry| format_size(entry.reclaimable_bytes))
        .collect();
    let size_width = formatted_sizes.iter().map(String::len).max().unwrap_or(0);
    let label_width = entries.iter().map(|entry| entry.target.label.len()).max().unwrap_or(0);

    for (entry, size_text) in entries.iter().zip(&formatted_sizes) {
        let display_path = format_display_path(&entry.target.path, display_root);
        let partial_note = if entry.reclaimable_bytes < entry.total_bytes {
            format!(" (of {})", format_size(entry.total_bytes))
        } else {
            String::new()
        };
        writeln!(
            writer,
            "  {:>size_width$}  {:<label_width$}  {}{}",
            size_text,
            entry.target.label,
            palette.dim.apply_to(display_path),
            palette.dim.apply_to(partial_note)
        )?;
    }
    Ok(())
}

/// Format `path` relative to `display_root`, with a leading `~` under home, or with forward slashes.
fn format_display_path(path: &Path, display_root: Option<&Path>) -> String {
    if let Some(root) = display_root
        && let Ok(relative) = path.strip_prefix(root)
        && !relative.as_os_str().is_empty()
    {
        return path_to_slash_string(relative);
    }
    if let Some(home) = dirs::home_dir()
        && let Ok(relative) = path.strip_prefix(&home)
        && !relative.as_os_str().is_empty()
    {
        return format!("~/{}", path_to_slash_string(relative));
    }
    path_to_slash_string(path)
}

/// Probe free disk space on the volume of `display_root` or the first discovered target.
fn disk_space_for_report(report: &ScanReport, display_root: Option<&Path>) -> Option<u64> {
    display_root.and_then(available_disk_space).or_else(|| {
        report
            .entries
            .first()
            .and_then(|entry| available_disk_space(&entry.target.path))
    })
}

#[cfg(test)]
mod test_report {
    use std::path::PathBuf;

    use super::*;
    use crate::clean::config::{
        CleanGranularity, CleanTarget, CleanTargetCategory, CliCleanOverrides, UserCleanConfig,
    };
    use crate::clean::detectors::SkippedTarget;
    use crate::clean::executor::CleanError;
    use crate::clean::scanner::CacheWarning;

    fn sample_report() -> ScanReport {
        ScanReport {
            entries: vec![
                ScannedTarget {
                    target: CleanTarget {
                        id: "rust-demo".to_owned(),
                        alias: Some("rust".to_owned()),
                        label: "demo (Rust target)".to_owned(),
                        category: CleanTargetCategory::Rust,
                        scope: CleanTargetScope::Project,
                        path: PathBuf::from("/work/demo/target"),
                        project_root: Some(PathBuf::from("/work/demo")),
                        granularity: CleanGranularity::Whole,
                        days: 0,
                        keep_empty_dir: false,
                    },
                    total_bytes: 2_000_000,
                    reclaimable_bytes: 2_000_000,
                    total_files: 40,
                    reclaimable_files: 40,
                    newest_modified: None,
                    reclaimable_entries: Vec::new(),
                    actionable: true,
                    skip_reason: None,
                },
                ScannedTarget {
                    target: CleanTarget {
                        id: "go-build".to_owned(),
                        alias: None,
                        label: "Go build cache".to_owned(),
                        category: CleanTargetCategory::Go,
                        scope: CleanTargetScope::Global,
                        path: PathBuf::from("/caches/go-build"),
                        project_root: None,
                        granularity: CleanGranularity::Files,
                        days: 7,
                        keep_empty_dir: false,
                    },
                    total_bytes: 5_000_000,
                    reclaimable_bytes: 1_000_000,
                    total_files: 100,
                    reclaimable_files: 20,
                    newest_modified: None,
                    reclaimable_entries: Vec::new(),
                    actionable: true,
                    skip_reason: None,
                },
            ],
            skipped: vec![SkippedTarget {
                label: "fresh (Rust target)".to_owned(),
                path: PathBuf::from("/work/fresh/target"),
                reason: SkipReason::NewerThanDays { days: 7 },
            }],
            warnings: vec![CacheWarning {
                message: "Reclaimable cache size is 2.86 MB (threshold: 1.00 MB).".to_owned(),
                target_id: None,
                bytes: 3_000_000,
                threshold: 1_000_000,
            }],
            total_bytes: 7_000_000,
            reclaimable_bytes: 3_000_000,
        }
    }

    #[test]
    fn renders_project_global_verbose_and_dryrun_sections() {
        let report = sample_report();
        let options = CleanOptions::resolve(
            &CliCleanOverrides {
                dry_run: true,
                verbose: true,
                ..CliCleanOverrides::default()
            },
            None,
            &UserCleanConfig::default(),
            None,
            "macos",
            false,
        )
        .unwrap();
        let palette = StylePalette::new(false);
        let mut buffer = Vec::new();
        write_scan_report(&mut buffer, &report, &options, &palette, Some(Path::new("/work"))).unwrap();
        let output = String::from_utf8(buffer).unwrap();

        assert!(output.contains("Project build directories:"), "{output}");
        assert!(output.contains("Global caches:"), "{output}");
        assert!(output.contains("demo/target"), "{output}");
        assert!(output.contains("(of "), "{output}");
        assert!(output.contains("Skipped:"), "{output}");
        assert!(output.contains("modified within the last 7 days"), "{output}");
        assert!(output.contains("Dry run: no files were deleted."), "{output}");
        assert!(output.contains("Warning: Reclaimable cache size"), "{output}");
    }

    #[test]
    fn quiet_mode_emits_only_warnings() {
        let report = sample_report();
        let options = CleanOptions::resolve(
            &CliCleanOverrides {
                quiet: true,
                ..CliCleanOverrides::default()
            },
            None,
            &UserCleanConfig::default(),
            None,
            "macos",
            false,
        )
        .unwrap();
        let palette = StylePalette::new(false);
        let mut buffer = Vec::new();
        write_scan_report(&mut buffer, &report, &options, &palette, None).unwrap();
        let output = String::from_utf8(buffer).unwrap();

        assert!(!output.contains("Project build directories:"));
        assert!(output.starts_with("Warning: Reclaimable cache size"));

        let empty_warnings = ScanReport {
            warnings: Vec::new(),
            ..report
        };
        let mut silent = Vec::new();
        write_scan_report(&mut silent, &empty_warnings, &options, &palette, None).unwrap();
        assert_eq!(silent, [] as [u8; 0]);
    }

    #[test]
    fn renders_execution_summary_with_preserved_binaries_and_errors() {
        let summary = CleanSummary {
            freed_bytes: 1_048_576,
            cleaned_targets: 2,
            preserved_executables: 3,
            errors: vec![CleanError {
                label: "locked".to_owned(),
                path: PathBuf::from("/tmp/locked"),
                message: "permission denied".to_owned(),
            }],
            cancelled: false,
        };
        let mut buffer = Vec::new();
        write_execution_summary(&mut buffer, &summary, &StylePalette::new(false)).unwrap();
        let output = String::from_utf8(buffer).unwrap();

        assert!(output.contains("Freed 1.00 MB across 2 targets (preserved 3 executables)."));
        assert!(output.contains("Error cleaning locked (/tmp/locked): permission denied"));
    }
}

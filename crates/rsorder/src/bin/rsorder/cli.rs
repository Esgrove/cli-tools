//! File discovery and the check and fix runs of `rsorder`.
//!
//! Collects the Rust files under the input paths, skipping excluded and git-ignored paths,
//! checks or fixes them in parallel, and prints the results in path order with a summary.

use std::env;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Error, Result};
use colored::Colorize;
use ignore::WalkBuilder;
use rayon::prelude::*;

use cli_tools_common::{count_label, print_error, print_green, print_yellow};
use cli_tools_rsorder::{CheckReport, WarningOptions};

use crate::config::Config;

/// Totals printed at the end of a check or fix run.
struct RunSummary {
    /// Total number of Rust files processed.
    file_count: usize,
    /// Total number of order violations found.
    violation_count: usize,
    /// Number of files containing at least one order violation.
    files_with_violations: usize,
    /// Total number of guideline warnings found.
    warning_count: usize,
    /// Number of files containing at least one guideline warning.
    files_with_warnings: usize,
    /// Number of files rewritten in fix mode.
    fixed_count: usize,
    /// Number of files that failed to read, parse, fix, or write.
    failed_count: usize,
    /// Whether the run operated in fix mode.
    fix: bool,
}

/// Result of processing one file.
enum FileOutcome {
    /// The check found these violations and warnings.
    Checked(CheckReport),
    /// The fix ran, and moved items when the value is `true`.
    Fixed(bool),
    /// The file could not be read, parsed, fixed, or written.
    Failed(Error),
}

/// Check or fix every Rust file under the configured paths and print the results.
///
/// Quiet mode prints only violations, errors, and denied warnings, without the summary or fixed files.
/// Returns exit code 1 when the check finds violations, any file fails, or `--deny-warnings` sees warnings.
///
/// # Errors
/// Returns an error if an input path cannot be resolved.
pub fn run(config: &Config) -> Result<ExitCode> {
    let files = collect_files(config)?;
    let active_warnings = if config.fix || (config.quiet && !config.deny_warnings) {
        None
    } else {
        config.warnings.as_ref()
    };
    let outcomes: Vec<FileOutcome> = files
        .par_iter()
        .map(|path| process_file(path, config.fix, active_warnings))
        .collect();
    let mut summary = RunSummary {
        file_count: files.len(),
        violation_count: 0,
        files_with_violations: 0,
        warning_count: 0,
        files_with_warnings: 0,
        fixed_count: 0,
        failed_count: 0,
        fix: config.fix,
    };
    for (path, outcome) in files.iter().zip(&outcomes) {
        let display_path = cli_tools_common::path_to_string_relative(path);
        if config.verbose {
            println!("{}", display_path.dimmed());
        }
        match outcome {
            FileOutcome::Checked(report) => {
                if !report.violations.is_empty() {
                    summary.files_with_violations += 1;
                    summary.violation_count += report.violations.len();
                }
                for violation in &report.violations {
                    println!("{}:{}: {violation}", display_path.bold(), violation.line);
                }
                if !report.warnings.is_empty() {
                    summary.files_with_warnings += 1;
                    summary.warning_count += report.warnings.len();
                }
                for warning in &report.warnings {
                    println!(
                        "{}:{}: {}: {warning}",
                        display_path.bold(),
                        warning.line,
                        "warning".yellow()
                    );
                }
            }
            FileOutcome::Fixed(changed) => {
                if *changed {
                    summary.fixed_count += 1;
                    if !config.quiet {
                        println!("Fixed {}", display_path.bold());
                    }
                }
            }
            FileOutcome::Failed(error) => {
                summary.failed_count += 1;
                print_error!("{display_path}: {error:#}");
            }
        }
    }
    if !config.quiet {
        print_summary(&summary);
        if summary.failed_count > 0 {
            print_error!(
                "{} could not be processed",
                count_label(summary.failed_count, "file", "files")
            );
        }
    }
    Ok(
        if summary.failed_count > 0
            || summary.violation_count > 0
            || (config.deny_warnings && summary.warning_count > 0)
        {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        },
    )
}

/// Print the summary line of a check or fix run.
fn print_summary(summary: &RunSummary) {
    let checked = count_label(summary.file_count, "file", "files");
    if summary.fix {
        if summary.fixed_count == 0 && summary.failed_count == 0 {
            print_green!("Checked {checked}, no issues found");
        } else {
            println!(
                "{}",
                format!(
                    "Checked {checked}, fixed {}",
                    count_label(summary.fixed_count, "file", "files")
                )
                .yellow()
            );
        }
    } else if summary.violation_count == 0 && summary.warning_count == 0 {
        if summary.failed_count == 0 {
            print_green!("Checked {checked}, no issues found");
        } else {
            println!("Checked {checked}");
        }
    } else if summary.violation_count == 0 {
        println!(
            "{}",
            format!(
                "Checked {checked}, found {} in {}",
                count_label(summary.warning_count, "warning", "warnings"),
                count_label(summary.files_with_warnings, "file", "files")
            )
            .yellow()
        );
    } else if summary.warning_count == 0 {
        println!(
            "{}",
            format!(
                "Checked {checked}, found {} in {}",
                count_label(summary.violation_count, "violation", "violations"),
                count_label(summary.files_with_violations, "file", "files")
            )
            .yellow()
        );
    } else {
        println!(
            "{}",
            format!(
                "Checked {checked}, found {} in {} and {} in {}",
                count_label(summary.violation_count, "violation", "violations"),
                count_label(summary.files_with_violations, "file", "files"),
                count_label(summary.warning_count, "warning", "warnings"),
                count_label(summary.files_with_warnings, "file", "files")
            )
            .yellow()
        );
    }
}

/// Check or fix one file.
fn process_file(path: &Path, fix: bool, warnings: Option<&WarningOptions>) -> FileOutcome {
    let result = if fix {
        cli_tools_rsorder::fix_file(path).map(FileOutcome::Fixed)
    } else if let Some(options) = warnings {
        cli_tools_rsorder::check_file_with_warnings(path, options).map(FileOutcome::Checked)
    } else {
        cli_tools_rsorder::check_file(path).map(|violations| {
            FileOutcome::Checked(CheckReport {
                violations,
                warnings: Vec::new(),
            })
        })
    };
    result.unwrap_or_else(FileOutcome::Failed)
}

/// Collect the Rust files under the configured paths in sorted order, without duplicates.
///
/// A file given directly is processed when it has the `rs` extension and is not excluded.
/// Directories are walked recursively, skipping hidden, excluded, and optionally git-ignored paths.
fn collect_files(config: &Config) -> Result<Vec<PathBuf>> {
    let roots: Vec<PathBuf> = if config.paths.is_empty() {
        vec![cli_tools_common::resolve_input_path(None)?]
    } else {
        config
            .paths
            .iter()
            .map(|path| cli_tools_common::resolve_input_path(Some(path)))
            .collect::<Result<_>>()?
    };
    let current_directory = env::current_dir().unwrap_or_default();
    let mut files = Vec::new();
    for root in roots {
        let base_directory = exclude_base(&root, &current_directory).to_path_buf();
        if root.is_file() {
            if !is_rust_file(&root) {
                print_yellow!(
                    "Skipping a file that is not Rust: {}",
                    cli_tools_common::path_to_string_relative(&root)
                );
            } else if !is_excluded(&root, &base_directory, &config.exclude) {
                files.push(root);
            }
            continue;
        }
        let excludes = config.exclude.clone();
        let walker = WalkBuilder::new(&root)
            .standard_filters(false)
            .git_ignore(config.use_gitignore)
            .git_global(config.use_gitignore)
            .git_exclude(config.use_gitignore)
            .ignore(config.use_gitignore)
            .parents(config.use_gitignore)
            .filter_entry(move |entry| {
                entry.depth() == 0
                    || !(cli_tools_common::should_skip_path(entry.path())
                        || is_excluded(entry.path(), &base_directory, &excludes))
            })
            .build();
        files.extend(
            walker
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_some_and(|file_type| file_type.is_file()))
                .map(ignore::DirEntry::into_path)
                .filter(|path| is_rust_file(path)),
        );
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Return whether a path has the `rs` extension.
fn is_rust_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "rs")
}

/// Return the directory that exclude patterns are matched below for one input path.
///
/// This is the current directory for a path inside it,
/// so a pattern such as "crates/slb/tests/fixtures" matches from the repository root.
/// For any other path it is the given directory itself, or the directory of a given file,
/// so the names of the directories above it never exclude anything.
fn exclude_base<'a>(root: &'a Path, current_directory: &'a Path) -> &'a Path {
    if root.starts_with(current_directory) {
        current_directory
    } else if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    }
}

/// Return whether any exclude pattern matches consecutive components of the path below the base directory.
fn is_excluded(path: &Path, base_directory: &Path, patterns: &[String]) -> bool {
    let relative = path.strip_prefix(base_directory).unwrap_or(path);
    let components: Vec<&str> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    patterns.iter().any(|pattern| {
        let parts: Vec<&str> = pattern.split(['/', '\\']).filter(|part| !part.is_empty()).collect();
        !parts.is_empty() && components.windows(parts.len()).any(|window| window == parts.as_slice())
    })
}

#[cfg(test)]
mod test_is_excluded {
    use super::*;

    fn excluded(path: &str, patterns: &[&str]) -> bool {
        let patterns: Vec<String> = patterns.iter().map(ToString::to_string).collect();
        is_excluded(Path::new(path), Path::new("/repo"), &patterns)
    }

    #[test]
    fn matches_consecutive_components_anywhere() {
        assert!(excluded("/repo/target/debug/build.rs", &["target"]));
        assert!(excluded(
            "/repo/crates/slb/tests/fixtures/order.rs",
            &["crates/slb/tests/fixtures"]
        ));
        assert!(excluded(
            "/repo/crates/slb/tests/fixtures/order.rs",
            &["tests/fixtures"]
        ));
        assert!(excluded(
            "/repo/crates/slb/tests/fixtures/order.rs",
            &["tests\\fixtures"]
        ));
    }

    #[test]
    fn partial_names_and_other_orders_do_not_match() {
        assert!(!excluded("/repo/crates/targets/lib.rs", &["target"]));
        assert!(!excluded("/repo/fixtures/tests/lib.rs", &["tests/fixtures"]));
        assert!(!excluded("/repo/src/lib.rs", &["", "/"]));
    }

    #[test]
    fn the_part_above_the_base_directory_is_ignored() {
        let patterns = vec!["repo".to_string()];
        assert!(!is_excluded(
            Path::new("/repo/src/lib.rs"),
            Path::new("/repo"),
            &patterns
        ));
    }
}

#[cfg(test)]
mod test_is_rust_file {
    use super::*;

    #[test]
    fn only_the_rs_extension_counts() {
        assert!(is_rust_file(Path::new("src/lib.rs")));
        assert!(!is_rust_file(Path::new("README.md")));
        assert!(!is_rust_file(Path::new("rs")));
    }
}

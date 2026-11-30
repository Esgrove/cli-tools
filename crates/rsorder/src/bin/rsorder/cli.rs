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
use cli_tools_rsorder::Violation;

use crate::config::Config;

/// Result of processing one file.
enum FileOutcome {
    /// The check found these violations.
    Checked(Vec<Violation>),
    /// The fix ran, and moved items when the value is `true`.
    Fixed(bool),
    /// The file could not be read, parsed, fixed, or written.
    Failed(Error),
}

/// Check or fix every Rust file under the configured paths and print the results.
///
/// Quiet mode prints only the violations and the errors, without the summary or the fixed files.
/// Returns exit code 1 when the check finds violations or any file fails, and success otherwise.
///
/// # Errors
/// Returns an error if an input path cannot be resolved.
pub fn run(config: &Config) -> Result<ExitCode> {
    let files = collect_files(config)?;
    let outcomes: Vec<FileOutcome> = files.par_iter().map(|path| process_file(path, config.fix)).collect();
    let mut violation_count = 0;
    let mut files_with_violations = 0;
    let mut fixed_count = 0;
    let mut failed_count = 0;
    for (path, outcome) in files.iter().zip(&outcomes) {
        let display_path = cli_tools_common::path_to_string_relative(path);
        if config.verbose {
            println!("{}", display_path.dimmed());
        }
        match outcome {
            FileOutcome::Checked(violations) => {
                if !violations.is_empty() {
                    files_with_violations += 1;
                    violation_count += violations.len();
                }
                for violation in violations {
                    println!("{}:{}: {violation}", display_path.bold(), violation.line);
                }
            }
            FileOutcome::Fixed(changed) => {
                if *changed {
                    fixed_count += 1;
                    if !config.quiet {
                        println!("Fixed {}", display_path.bold());
                    }
                }
            }
            FileOutcome::Failed(error) => {
                failed_count += 1;
                print_error!("{display_path}: {error:#}");
            }
        }
    }
    if !config.quiet {
        print_summary(
            files.len(),
            violation_count,
            files_with_violations,
            fixed_count,
            failed_count,
            config.fix,
        );
        if failed_count > 0 {
            print_error!("{} could not be processed", count_label(failed_count, "file", "files"));
        }
    }
    Ok(if failed_count > 0 || violation_count > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Print the summary line of a check or fix run.
fn print_summary(
    file_count: usize,
    violation_count: usize,
    files_with_violations: usize,
    fixed_count: usize,
    failed_count: usize,
    fix: bool,
) {
    let checked = count_label(file_count, "file", "files");
    if fix {
        if fixed_count == 0 && failed_count == 0 {
            print_green!("Checked {checked}, no issues found");
        } else {
            println!(
                "{}",
                format!("Checked {checked}, fixed {}", count_label(fixed_count, "file", "files")).yellow()
            );
        }
    } else if violation_count == 0 {
        if failed_count == 0 {
            print_green!("Checked {checked}, no issues found");
        } else {
            println!("Checked {checked}");
        }
    } else {
        println!(
            "{}",
            format!(
                "Checked {checked}, found {} in {}",
                count_label(violation_count, "violation", "violations"),
                count_label(files_with_violations, "file", "files")
            )
            .yellow()
        );
    }
}

/// Check or fix one file.
fn process_file(path: &Path, fix: bool) -> FileOutcome {
    let result = if fix {
        cli_tools_rsorder::fix_file(path).map(FileOutcome::Fixed)
    } else {
        cli_tools_rsorder::check_file(path).map(FileOutcome::Checked)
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
        if root.is_file() {
            if !is_rust_file(&root) {
                print_yellow!(
                    "Skipping a file that is not Rust: {}",
                    cli_tools_common::path_to_string_relative(&root)
                );
            } else if !is_excluded(&root, &current_directory, &config.exclude) {
                files.push(root);
            }
            continue;
        }
        let excludes = config.exclude.clone();
        let filter_directory = current_directory.clone();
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
                        || is_excluded(entry.path(), &filter_directory, &excludes))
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

/// Return whether any exclude pattern matches consecutive components of the path.
///
/// The path is taken relative to the current directory when it is inside it,
/// so a pattern such as "crates/slb/tests/fixtures" matches from the repository root.
fn is_excluded(path: &Path, current_directory: &Path, patterns: &[String]) -> bool {
    let relative = path.strip_prefix(current_directory).unwrap_or(path);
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
    fn the_part_above_the_current_directory_is_ignored() {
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

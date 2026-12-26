//! Running one transfer in this process, or printing what it would do.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use cli_tools_common::{format_duration, format_size, print_error, print_yellow_bold};
use colored::Colorize;

#[cfg(windows)]
use cli_tools_filemove::clipboard::ClipboardFiles;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::drives::mixed_type_warnings;
use cli_tools_filemove::{
    DriveMap, FileOutcome, JobControl, JobEnvironment, JobLocks, JobProgress, JobSnapshot, JobState, JobSummary,
    Operation, PlanItem, Planner, TransferJob, run_job,
};

#[cfg(windows)]
use crate::PasteArgs;
use crate::prompt::PromptResolver;
use crate::queue::hand_off;
use crate::reporter::Reporter;
use crate::{TransferArgs, TransferPaths};

/// Exit code of a program that was stopped with Ctrl+C.
const INTERRUPTED_EXIT_CODE: u8 = 130;

/// Run or print the transfer that the arguments describe.
pub fn transfer(operation: Operation, args: &TransferArgs, verbose: bool) -> Result<ExitCode> {
    let config = FilemoveConfig::load()?;
    let TransferPaths { mut sources, target } = args.split_paths()?;
    if let Some(list) = &args.list {
        sources.extend(read_source_list(list)?);
    }
    ensure_directory(&target)?;
    let job = TransferJob::new(operation, sources, &target, args.options.resolve(&config))?;
    if args.print {
        return Ok(print_plan(&job));
    }
    hand_off_or_run(&job, args.no_gui, &config, verbose)
}

/// Transfer the files that were copied or cut in another program.
#[cfg(windows)]
pub fn paste(args: &PasteArgs, verbose: bool) -> Result<ExitCode> {
    let config = FilemoveConfig::load()?;
    ensure_directory(&args.target)?;
    let files = ClipboardFiles::read()?.context("There are no files on the clipboard")?;
    let options = args.options.resolve(&config);
    let job = TransferJob::new(files.operation, files.sources.clone(), &args.target, options)?;
    let exit_code = hand_off_or_run(&job, args.no_gui, &config, verbose)?;
    if let Err(error) = files.clear_after_move() {
        cli_tools_common::print_warning!("{error:#}");
    }
    Ok(exit_code)
}

/// Give a job to the queue of the window, or run it here when there is none or it is not wanted.
fn hand_off_or_run(job: &TransferJob, no_gui: bool, config: &FilemoveConfig, verbose: bool) -> Result<ExitCode> {
    if !no_gui && let Some(id) = hand_off(job)? {
        println!("Queued as job {id}");
        return Ok(ExitCode::SUCCESS);
    }
    run(job, config, verbose)
}

/// Fail for a target that is something else than a directory. A missing one is created by the job.
fn ensure_directory(target: &Path) -> Result<()> {
    anyhow::ensure!(
        !target.exists() || target.is_dir(),
        "The target is not a directory: {}",
        target.display()
    );
    Ok(())
}

/// Run a job and print its result.
fn run(job: &TransferJob, config: &FilemoveConfig, verbose: bool) -> Result<ExitCode> {
    let drives = DriveMap::new(config.drive_config());
    let job_drives = drives
        .drives_of_job(job)
        .context("Failed to find the drives of the transfer")?;
    let used: Vec<_> = job
        .sources
        .iter()
        .map(|source| source.path.as_path())
        .chain([job.target.as_path()])
        .filter_map(|path| drives.find(path).ok())
        .collect();
    for warning in mixed_type_warnings(&used) {
        cli_tools_common::print_warning!("{warning}");
    }

    let locks = JobLocks::open_default().context("Failed to open the lock database")?;
    let settings = config.run_settings(job_drives.run_settings(&job.options));
    let control = Arc::new(JobControl::new(job.options));
    let progress = JobProgress::default();
    let reporter = Reporter::new(job.operation, verbose);
    stop_on_interrupt(&control)?;

    let start = Instant::now();
    let summary = run_job(
        job,
        JobEnvironment {
            control: &control,
            progress: &progress,
            observer: &reporter,
            resolver: &PromptResolver::new(reporter.bars(), &control),
            backend: &config.backend(),
            locks: &locks,
            recorder: None,
            settings: &settings,
            earlier: None,
        },
    );
    reporter.finish();

    let snapshot = progress.snapshot();
    println!(
        "{}",
        describe_summary(job.operation, &summary, &snapshot, start.elapsed())
    );
    if let Some(error) = &summary.error {
        print_error!("{error}");
    }
    Ok(match summary.state {
        JobState::Cancelled | JobState::Waiting => ExitCode::from(INTERRUPTED_EXIT_CODE),
        JobState::Failed => ExitCode::FAILURE,
        _ if snapshot.files_failed > 0 => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    })
}

/// Stop after the files in flight at the first Ctrl+C, in the middle of them at the second, and quit at the third.
fn stop_on_interrupt(control: &Arc<JobControl>) -> Result<()> {
    let control = Arc::clone(control);
    let count = AtomicU32::new(0);
    ctrlc::set_handler(move || match count.fetch_add(1, Ordering::SeqCst) {
        0 => {
            eprintln!(
                "\n{}",
                "Finishing the current files, press Ctrl+C again to stop them".yellow()
            );
            control.drain();
        }
        1 => control.cancel(),
        _ => {
            #[expect(clippy::exit, reason = "a drive that does not answer cannot be waited for")]
            std::process::exit(i32::from(INTERRUPTED_EXIT_CODE));
        }
    })
    .context("Failed to set the Ctrl+C handler")
}

/// Print what a job would do.
fn print_plan(job: &TransferJob) -> ExitCode {
    let verb = match job.operation {
        Operation::Copy => "Copy",
        Operation::Move => "Move",
    };
    let mut files = 0;
    let mut bytes = 0;
    let mut has_failures = false;
    for item in Planner::new(job) {
        match item {
            PlanItem::CreateDirectory(directory) => {
                if !directory.target.is_dir() {
                    println!("Create {}", directory.target.display());
                }
            }
            PlanItem::RenameDirectory(directory) => {
                files += 1;
                println!(
                    "Move directory {} -> {}",
                    directory.source.display(),
                    directory.target.display()
                );
            }
            PlanItem::File(file) => {
                files += 1;
                bytes += file.size;
                let exists = file.duplicate || file.target.symlink_metadata().is_ok();
                let conflict = if exists {
                    format!(" (exists, {})", job.options.effective_conflict())
                } else {
                    String::new()
                };
                println!(
                    "{verb} {} -> {}{}",
                    file.source.display(),
                    file.target.display(),
                    conflict.yellow()
                );
            }
            PlanItem::Unplanned(result) => match result.outcome {
                FileOutcome::Failed(reason) => {
                    has_failures = true;
                    print_error!("{}: {reason}", result.source.display());
                }
                FileOutcome::Skipped(reason) => println!("Skip {}: {reason}", result.source.display()),
                FileOutcome::Copied { .. } | FileOutcome::Renamed => {}
            },
        }
    }
    print_yellow_bold!("Print mode, nothing was changed: {files} items, {}", format_size(bytes));
    if has_failures {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Read the sources from a file with one path per line.
fn read_source_list(path: &Path) -> Result<Vec<PathBuf>> {
    let content = fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(content
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(PathBuf::from)
        .collect())
}

/// One line that tells what a job did.
fn describe_summary(
    operation: Operation,
    summary: &JobSummary,
    snapshot: &JobSnapshot,
    elapsed: std::time::Duration,
) -> String {
    let verb = match operation {
        Operation::Copy => "Copied",
        Operation::Move => "Moved",
    };
    let transferred = snapshot
        .files_done
        .saturating_sub(snapshot.files_failed + snapshot.files_skipped);
    let mut parts = vec![format!(
        "{verb} {transferred} of {} files, {} copied in {}",
        snapshot.files_total,
        format_size(snapshot.bytes_copied),
        format_duration(elapsed)
    )];
    for (count, name) in [
        (snapshot.files_verified, "verified"),
        (snapshot.files_skipped, "skipped"),
        (snapshot.files_failed, "failed"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {name}"));
        }
    }
    match summary.state {
        JobState::Cancelled | JobState::Waiting => parts.push(format!("stopped with {} left", summary.files_left)),
        JobState::Failed => parts.push(format!("{} not started", summary.files_left)),
        _ => {}
    }
    parts.join(", ")
}

#[cfg(test)]
mod test_run {
    use std::time::Duration;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn a_source_list_ignores_empty_lines_and_a_byte_order_mark() {
        let tree = TempTree::new();
        let list = tree.file_with("list.txt", "\u{feff}C:\\one file.txt\r\n\r\n  \nD:\\two\n");
        assert_eq!(
            read_source_list(&list).unwrap(),
            [PathBuf::from(r"C:\one file.txt"), PathBuf::from(r"D:\two")]
        );
        read_source_list(&tree.join("missing.txt")).unwrap_err();
    }

    #[test]
    fn the_summary_names_only_what_happened() {
        let snapshot = JobSnapshot {
            files_total: 10,
            files_done: 10,
            files_verified: 10,
            bytes_copied: 1024,
            ..JobSnapshot::default()
        };
        let summary = |state, files_left| JobSummary {
            state,
            problems: Vec::new(),
            files_left,
            error: None,
        };
        let text = describe_summary(
            Operation::Copy,
            &summary(JobState::Finished, 0),
            &snapshot,
            Duration::from_secs(1),
        );
        assert!(text.starts_with("Copied 10 of 10 files, "), "{text}");
        assert!(text.ends_with(", 10 verified"), "{text}");

        let stopped = JobSnapshot {
            files_done: 6,
            files_failed: 1,
            files_skipped: 2,
            files_verified: 0,
            ..snapshot
        };
        let text = describe_summary(
            Operation::Move,
            &summary(JobState::Waiting, 4),
            &stopped,
            Duration::from_secs(1),
        );
        assert!(text.starts_with("Moved 3 of 10 files, "), "{text}");
        assert!(text.ends_with(", 2 skipped, 1 failed, stopped with 4 left"), "{text}");
    }
}

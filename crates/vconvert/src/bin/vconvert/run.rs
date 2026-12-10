//! Running the selected vconvert mode.
//!
//! Opens the database and the run log, then runs a scan, processes the pending files from the database,
//! or runs one of the database commands.

use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail, ensure};
use cli_tools_vconvert::{Database, ProcessingOutcome, RunSummary, VideoConvert};
use colored::Colorize;

use crate::cli::{
    DatabaseMode, clean_scan_cache, clear_database, list_extensions, migrate_database, show_database_contents,
};
use crate::config::Config;
use crate::logger::FileLogger;
use crate::reporter::{Reporter, SharedPathChanges};

/// Run the mode selected by the config.
///
/// Setting the abort flag stops a conversion run after the current file.
/// Completed renames and removals are recorded in `path_changes` until they are applied to the filefind index.
/// Mutating database maintenance commands (`--clear-db`, `--clean-cache`, and `--migrate-db`) are rejected
/// before opening a writable database whenever preview mode (`--print` or `dryrun = true`) is active.
///
/// # Errors
/// Returns an error if database operations, tool checks, scanning, or video processing fail.
pub fn run(config: &Config, abort_flag: &AtomicBool, path_changes: &SharedPathChanges) -> Result<()> {
    match config.database_mode {
        Some(DatabaseMode::Clear) => {
            reject_mutating_db_mode_in_preview(config, "--clear-db")?;
            Database::open_default().and_then(|database| clear_database(&database))
        }
        Some(DatabaseMode::Show) => {
            if let Some(pending) = Database::pending_migration()? {
                bail!("{}", pending.format_message("vconvert", "vconvert --migrate-db"));
            }
            let database = Database::open_read_only()?;
            show_database_contents(database.as_ref(), config)
        }
        Some(DatabaseMode::ListExtensions) => {
            if let Some(pending) = Database::pending_migration()? {
                bail!("{}", pending.format_message("vconvert", "vconvert --migrate-db"));
            }
            let database = Database::open_read_only()?;
            list_extensions(database.as_ref(), config.verbose)
        }
        Some(DatabaseMode::CleanScanCache) => {
            reject_mutating_db_mode_in_preview(config, "--clean-cache")?;
            Database::open_default().and_then(|mut database| clean_scan_cache(&mut database, config.verbose))
        }
        Some(DatabaseMode::Migrate) => {
            reject_mutating_db_mode_in_preview(config, "--migrate-db")?;
            Database::open_default().and_then(|database| migrate_database(&database))
        }
        Some(DatabaseMode::Process) => {
            if config.options.dry_run
                && let Some(pending) = Database::pending_migration()?
            {
                bail!("{}", pending.format_message("vconvert", "vconvert --migrate-db"));
            }
            require_media_tools(config)?;
            let logger = create_logger(config)?;
            run_from_database(config, logger, abort_flag, path_changes)
        }
        None => {
            require_media_tools(config)?;
            let logger = create_logger(config)?;
            run_scan(config, logger, abort_flag, path_changes)
        }
    }
}

/// Refuse mutating database maintenance commands when preview mode is active via `--print` or config `dryrun`.
fn reject_mutating_db_mode_in_preview(config: &Config, flag: &str) -> Result<()> {
    if config.options.dry_run {
        bail!(
            "Cannot run {flag} in preview mode (--print or dryrun = true in config); \
             disable preview mode to modify the database"
        );
    }
    Ok(())
}

/// Stop before any work when a media tool the run needs is not on `PATH`.
///
/// Every run probes files with ffprobe, and only a real run starts ffmpeg.
fn require_media_tools(config: &Config) -> Result<()> {
    cli_tools_media::require_media_tool("ffprobe")?;
    if !config.options.dry_run {
        cli_tools_media::require_media_tool("ffmpeg")?;
    }
    Ok(())
}

/// Create a file logger for real runs, or a no-op logger for dry-run previews.
fn create_logger(config: &Config) -> Result<FileLogger> {
    if config.options.dry_run {
        return Ok(FileLogger::noop());
    }
    let logger = FileLogger::new()?;
    logger.log_init(config);
    Ok(logger)
}

/// Scan the input paths and process the files found.
fn run_scan(
    config: &Config,
    logger: FileLogger,
    abort_flag: &AtomicBool,
    path_changes: &SharedPathChanges,
) -> Result<()> {
    let mut database = if config.options.dry_run {
        match Database::open_read_only()? {
            Some(existing) => existing,
            None => Database::open_in_memory()?,
        }
    } else {
        Database::open_default()?
    };
    if config.verbose {
        println!("Database: {}", Database::path().display());
    }

    let reporter = Reporter::new(config, logger, std::sync::Arc::clone(path_changes));
    let converter = VideoConvert::new(config.options.clone(), &reporter);
    let result = converter.run(&mut database, abort_flag);
    reporter.update_filefind_index();
    let Some(summary) = result? else {
        println!("No video files found");
        return Ok(());
    };

    reporter.finish(&summary);
    processing_status(&summary)
}

/// Process the pending files stored in the database, then show what remains there.
fn run_from_database(
    config: &Config,
    logger: FileLogger,
    abort_flag: &AtomicBool,
    path_changes: &SharedPathChanges,
) -> Result<()> {
    let mut database = if config.options.dry_run {
        let Some(existing) = Database::open_read_only()? else {
            println!("No pending files in database matching filters");
            return Ok(());
        };
        existing
    } else {
        Database::open_default()?
    };

    let reporter = Reporter::new(config, logger, std::sync::Arc::clone(path_changes));
    let converter = VideoConvert::new(config.options.clone(), &reporter);
    let result = converter.run_from_database(&mut database, abort_flag);
    reporter.update_filefind_index();
    let Some(summary) = result? else {
        println!("No pending files in database matching filters");
        return Ok(());
    };

    reporter.finish(&summary);

    let database_stats = database.get_stats()?;
    if database_stats.total_files > 0 {
        println!("\n{}", "Remaining in database:".bold());
        println!("{database_stats}");
    }

    processing_status(&summary)
}

/// Return the command status after the conversion and database summaries have been printed.
fn processing_status(summary: &RunSummary) -> Result<()> {
    if summary.stats.has_successes() {
        return Ok(());
    }
    if summary.outcome == ProcessingOutcome::OutOfDiskSpace {
        bail!("{}", summary.outcome);
    }
    ensure!(
        summary.stats.files_failed == 0,
        "No requested video processing succeeded"
    );
    Ok(())
}

//! Command-line entry point for the video conversion tool.
//!
//! Defines CLI arguments and subcommands, installs the Ctrl+C handler,
//! and dispatches conversion, the database commands, or completion generation.

mod cli;
mod config;
mod logger;
mod reporter;
mod run;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use clap::{Parser, Subcommand};
use cli_tools_common::CompletionArgs;
use colored::Colorize;

use crate::cli::{DatabaseMode, EncoderArgument, SortOrderArgument};
use crate::config::{Config, VideoConvertConfig};
use crate::reporter::SharedPathChanges;

/// Command-line arguments for `vconvert`.
#[derive(Parser)]
#[command(author, version = cli_tools_version::VERSION_INFO, name = env!("CARGO_BIN_NAME"), about = "Convert video files to HEVC (H.265) format using ffmpeg hardware acceleration")]
pub(crate) struct VideoConvertArgs {
    /// Subcommand to run instead of the default action.
    #[command(subcommand)]
    command: Option<VideoConvertCommand>,

    /// Input files or directories, defaults to the current directory
    #[arg(value_hint = clap::ValueHint::AnyPath, value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Convert all known video file types
    #[arg(short = 'a', long)]
    all: bool,

    /// Minimum bitrate in kbps, overrides resolution based defaults
    #[arg(short = 'b', long, name = "BITRATE")]
    bitrate: Option<u64>,

    /// Limit the number of files to convert
    #[arg(short = 'c', long)]
    count: Option<usize>,

    /// Delete input files immediately instead of moving to trash
    #[arg(short = 'd', long)]
    delete: bool,

    /// Print commands without running them
    #[arg(short = 'p', long)]
    print: bool,

    /// Overwrite existing output files
    #[arg(short = 'f', long)]
    force: bool,

    /// Include files that match the given pattern
    #[arg(short = 'n', long, num_args = 1, action = clap::ArgAction::Append, name = "INCLUDE")]
    include: Vec<String>,

    /// Exclude files that match the given pattern
    #[arg(short = 'e', long, num_args = 1, action = clap::ArgAction::Append, name = "EXCLUDE")]
    exclude: Vec<String>,

    /// Override file extensions to convert
    #[arg(short = 't', long, num_args = 1, action = clap::ArgAction::Append, name = "EXTENSION", conflicts_with_all = ["all", "other"])]
    extension: Vec<String>,

    /// Convert all known video file types except MP4 files
    #[arg(short = 'o', long, conflicts_with = "all")]
    other: bool,

    /// Recurse into subdirectories
    #[arg(short = 'r', long)]
    recurse: bool,

    /// Skip conversion
    #[arg(short = 'k', long)]
    skip_convert: bool,

    /// Delete source file if converted x265 file already exists
    #[arg(short = 'x', long)]
    delete_duplicates: bool,

    /// Movie mode: preserve MKV container, metadata, and selected stream languages
    #[arg(short = 'm', long)]
    movie: bool,

    /// Skip remuxing
    #[arg(short = 'M', long)]
    skip_remux: bool,

    /// Sort files
    #[arg(short = 's', long, name = "ORDER", num_args = 0..=1, default_missing_value = "bitrate")]
    sort: Option<SortOrderArgument>,

    /// Print verbose output
    #[arg(short = 'v', long, global = true)]
    verbose: bool,

    /// Process files from database instead of scanning
    #[arg(short = 'D', long = "from-db", group = "db_mode")]
    from_db: bool,

    /// Clear all entries from the database
    #[arg(short = 'C', long = "clear-db", group = "db_mode")]
    clear_db: bool,

    /// Show database statistics and contents
    #[arg(short = 'S', long = "show-db", group = "db_mode")]
    show_db: bool,

    /// List file extension counts in the database
    #[arg(short = 'E', long = "list-extensions", group = "db_mode")]
    list_extensions: bool,

    /// Remove stale entries from the scan cache
    #[arg(short = 'X', long = "clean-cache", group = "db_mode")]
    clean_cache: bool,

    /// Migrate legacy SQLite tables into cli-tools.redb without scanning or converting
    #[arg(short = 'G', long = "migrate-db", group = "db_mode")]
    migrate_db: bool,

    /// Maximum bitrate in kbps
    #[arg(short = 'B', long = "max-bitrate", name = "MAX_BITRATE")]
    max_bitrate: Option<u64>,

    /// Minimum duration in seconds
    #[arg(short = 'u', long = "min-duration", name = "MIN_DURATION")]
    min_duration: Option<f64>,

    /// Maximum duration in seconds
    #[arg(short = 'U', long = "max-duration", name = "MAX_DURATION")]
    max_duration: Option<f64>,

    /// Skip files where either width or height is smaller than PIXELS
    #[arg(short = 'R', long = "min-resolution", name = "PIXELS")]
    min_resolution: Option<u32>,

    /// Maximum number of files to display
    #[arg(short = 'L', long = "display-limit", name = "LIMIT")]
    display_limit: Option<usize>,

    /// Hardware HEVC encoder (auto uses `VideoToolbox` on Apple Silicon and requires NVENC elsewhere)
    #[arg(short = 'g', long = "encoder", name = "ENCODER")]
    encoder: Option<EncoderArgument>,
}

/// Subcommands for vconvert.
#[derive(Subcommand)]
enum VideoConvertCommand {
    /// Generate shell completion script
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

impl VideoConvertArgs {
    /// Get the database operation mode if any database flag is set.
    pub const fn database_mode(&self) -> Option<DatabaseMode> {
        if self.from_db {
            Some(DatabaseMode::Process)
        } else if self.clear_db {
            Some(DatabaseMode::Clear)
        } else if self.show_db {
            Some(DatabaseMode::Show)
        } else if self.list_extensions {
            Some(DatabaseMode::ListExtensions)
        } else if self.clean_cache {
            Some(DatabaseMode::CleanScanCache)
        } else if self.migrate_db {
            Some(DatabaseMode::Migrate)
        } else {
            None
        }
    }
}

/// Parse arguments, configure Ctrl+C handling, run `vconvert`, and enqueue index updates.
fn main() -> Result<()> {
    let args = VideoConvertArgs::parse();
    if let Some(VideoConvertCommand::Completion(completion)) = &args.command {
        return completion.generate::<VideoConvertArgs>(args.verbose, env!("CARGO_BIN_NAME"));
    }

    let user_config = VideoConvertConfig::get_user_config()?;
    let config = Config::try_from_args(args, user_config)?;

    let abort_flag = Arc::new(AtomicBool::new(false));
    let path_changes = SharedPathChanges::default();
    if config.processes_files() {
        let abort_flag_handler = Arc::clone(&abort_flag);
        let path_changes_handler = Arc::clone(&path_changes);
        ctrlc::set_handler(move || {
            if abort_flag_handler.load(Ordering::SeqCst) {
                // Second Ctrl+C - terminate active ffmpeg child, remove staged outputs, and release active locks.
                cli_tools_vconvert::ffmpeg::request_force_abort();
                for _ in 0..40 {
                    if !cli_tools_vconvert::ffmpeg::has_active_command() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                cli_tools_vconvert::ffmpeg::cleanup_registered_resources();
                // Files finished before the forced exit are already renamed or removed on disk.
                reporter::apply_path_changes(&path_changes_handler);
                std::process::exit(130);
            }
            println!("\n{}", "Received Ctrl+C, finishing current file...".yellow().bold());
            abort_flag_handler.store(true, Ordering::SeqCst);
        })
        .expect("Failed to set Ctrl+C handler");
    }

    run::run(&config, &abort_flag, &path_changes)
}

#[cfg(test)]
mod test_video_convert_args_parsing {
    use super::*;

    #[test]
    fn uses_expected_defaults() {
        let args = VideoConvertArgs::try_parse_from(["vconvert"]).expect("Failed to parse default arguments");

        assert!(args.command.is_none());
        assert_eq!(args.paths, [] as [std::path::PathBuf; 0]);
        assert!(args.bitrate.is_none());
        assert!(args.count.is_none());
        assert_eq!(args.include, [] as [String; 0]);
        assert_eq!(args.exclude, [] as [String; 0]);
        assert_eq!(args.extension, [] as [String; 0]);
        assert!(args.sort.is_none());
        assert!(!args.verbose);
        assert_eq!(args.database_mode(), None);
    }

    #[test]
    fn parses_paths_filters_and_limits() {
        let args = VideoConvertArgs::try_parse_from([
            "vconvert",
            "movies",
            "--bitrate",
            "9000",
            "--count",
            "4",
            "--include",
            "Director",
            "--include",
            "Extended",
            "--exclude",
            "Sample",
            "--extension",
            "MKV",
            "--extension",
            "MP4",
            "--max-bitrate",
            "20000",
            "--min-duration",
            "60.5",
            "--max-duration",
            "7200",
            "--min-resolution",
            "720",
            "--display-limit",
            "25",
            "--recurse",
            "--movie",
            "--verbose",
        ])
        .expect("Failed to parse filtering arguments");

        assert_eq!(args.paths, vec![PathBuf::from("movies")]);
        assert_eq!(args.bitrate, Some(9000));
        assert_eq!(args.count, Some(4));
        assert_eq!(args.include, ["Director", "Extended"]);
        assert_eq!(args.exclude, ["Sample"]);
        assert_eq!(args.extension, ["MKV", "MP4"]);
        assert_eq!(args.max_bitrate, Some(20_000));
        assert_eq!(args.min_duration, Some(60.5));
        assert_eq!(args.max_duration, Some(7200.0));
        assert_eq!(args.min_resolution, Some(720));
        assert_eq!(args.display_limit, Some(25));
        assert!(args.recurse);
        assert!(args.movie);
        assert!(args.verbose);
    }

    #[test]
    fn parses_multiple_paths_with_interspersed_options() {
        let args =
            VideoConvertArgs::try_parse_from(["vconvert", "movies", "clip.mkv", "--recurse", "series", "--print"])
                .expect("Failed to parse multiple paths");

        assert_eq!(
            args.paths,
            vec![
                PathBuf::from("movies"),
                PathBuf::from("clip.mkv"),
                PathBuf::from("series")
            ]
        );
        assert!(args.recurse);
        assert!(args.print);
    }

    #[test]
    fn completion_remains_available_with_multiple_path_arguments() {
        let args = VideoConvertArgs::try_parse_from(["vconvert", "completion", "bash"])
            .expect("Failed to parse completion command");

        assert!(matches!(
            args.command,
            Some(VideoConvertCommand::Completion(CompletionArgs {
                shell: clap_complete::Shell::Bash,
                ..
            }))
        ));
        assert_eq!(args.paths, [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn sort_flag_uses_bitrate_when_value_is_omitted() {
        let args = VideoConvertArgs::try_parse_from(["vconvert", "--sort"])
            .expect("Failed to parse sort flag without a value");

        assert_eq!(args.sort, Some(SortOrderArgument::Bitrate));
    }

    #[test]
    fn parses_explicit_sort_order() {
        let args = VideoConvertArgs::try_parse_from(["vconvert", "--sort", "duration-asc"])
            .expect("Failed to parse explicit sort order");

        assert_eq!(args.sort, Some(SortOrderArgument::DurationAsc));
    }

    #[test]
    fn rejects_conflicting_extension_modes() {
        let result = VideoConvertArgs::try_parse_from(["vconvert", "--all", "--other"]);

        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_database_mode_selection {
    use super::*;

    #[test]
    fn maps_each_database_flag_to_its_mode() {
        let cases = [
            ("--from-db", DatabaseMode::Process),
            ("--clear-db", DatabaseMode::Clear),
            ("--show-db", DatabaseMode::Show),
            ("--list-extensions", DatabaseMode::ListExtensions),
            ("--clean-cache", DatabaseMode::CleanScanCache),
        ];

        for (flag, expected_mode) in cases {
            let args =
                VideoConvertArgs::try_parse_from(["vconvert", flag]).expect("Failed to parse database mode argument");
            assert_eq!(args.database_mode(), Some(expected_mode));
        }
    }

    #[test]
    fn rejects_multiple_database_modes() {
        let result = VideoConvertArgs::try_parse_from(["vconvert", "--from-db", "--show-db"]);

        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_completion_command_parsing {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn parses_shell_and_install_option() {
        let args = VideoConvertArgs::try_parse_from(["vconvert", "--verbose", "completion", "bash", "--install"])
            .expect("Failed to parse completion command");

        assert!(args.verbose);
        assert!(matches!(
            args.command,
            Some(VideoConvertCommand::Completion(CompletionArgs {
                shell: clap_complete::Shell::Bash,
                install: true
            }))
        ));
    }

    #[test]
    fn command_definition_is_valid() {
        VideoConvertArgs::command().debug_assert();
    }
}

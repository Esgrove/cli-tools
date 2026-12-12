//! Command-line interface for filefind file search.

mod cli;
mod config;
mod content_hash;
mod hyperlink;
mod mover;
mod query;
#[cfg(test)]
mod test_utils;
mod utils;
mod web;

use std::path::PathBuf;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

use cli_tools_common::generate_shell_completion;
use filefind_common::config::{HyperlinkMode, UserConfig};
use filefind_common::{DuplicateMatch, DuplicateOptions};

use crate::cli::DuplicatesRequest;
use crate::config::CliConfig;
use crate::query::QueryBackend;

#[derive(Parser)]
#[command(
    author,
    version = cli_tools_version::VERSION_INFO,
    name = env!("CARGO_BIN_NAME"),
    about
)]
/// Command-line arguments for the filefind search tool.
pub struct FileFindCli {
    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Search patterns (supports glob patterns like *.txt)
    pub patterns: Vec<String>,

    /// Match all patterns (logical AND)
    #[arg(short = 'a', long)]
    pub all: bool,

    /// Use regex pattern for search
    #[arg(short = 'r', long)]
    pub regex: bool,

    /// Case-sensitive search
    #[arg(short = 'c', long)]
    pub case: bool,

    /// Search only in specific drives. Accepts: "C", "C:", or "C:\"
    #[arg(short = 'd', long, name = "DRIVE", action = clap::ArgAction::Append)]
    pub drive: Vec<String>,

    /// Only show files
    #[arg(short = 'f', long)]
    pub files: bool,

    /// Only show directories
    #[arg(short = 'D', long)]
    pub dirs: bool,

    /// Move all matching files to the specified directory
    #[arg(short = 'm', long = "move", value_name = "DIR", conflicts_with = "dirs")]
    pub move_to: Option<PathBuf>,

    /// Force overwrite existing files at the move destination
    #[arg(short = 'F', long, requires = "move_to")]
    pub force: bool,

    /// Maximum number of files to show per directory
    #[arg(short = 'n', long, name = "COUNT", default_value_t = 20)]
    pub limit: usize,

    /// Output format.
    #[arg(short = 'o', long, value_enum, conflicts_with_all = ["list", "info", "name"])]
    pub output: Option<OutputFormatArg>,

    /// List output (shortcut for --output list)
    #[arg(short = 'l', long, conflicts_with_all = ["output", "info", "name"])]
    pub list: bool,

    /// Name-only output (shortcut for --output name)
    #[arg(short = 'N', long, conflicts_with_all = ["output", "list", "info"])]
    pub name: bool,

    /// Sort results by this field.
    #[arg(short = 's', long, value_enum)]
    pub sort: Option<SortBy>,

    /// Emit clickable terminal hyperlinks for result paths
    #[arg(short = 'L', long = "links", value_enum, name = "MODE")]
    pub links: Option<HyperlinkMode>,

    /// Info output with file sizes (shortcut for --output info)
    #[arg(short = 'i', long, conflicts_with_all = ["output", "list", "name"])]
    pub info: bool,

    /// Print verbose output.
    #[arg(short = 'v', long, global = true)]
    pub verbose: bool,

    /// Exact pattern matches only
    #[arg(short = 'e', long)]
    pub exact: bool,
}

/// Subcommands for the CLI.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show index statistics
    Stats,

    /// List all indexed volumes
    Volumes {
        /// Sort volumes by this field
        #[arg(short, long, value_enum, num_args = 0..=1, default_missing_value = "size")]
        sort: Option<VolumeSortBy>,
    },

    /// Find duplicate files (same name ignoring extension and case by default)
    Duplicates {
        /// Search only in specific drives. Accepts: "C", "C:", or "C:\"
        #[arg(short = 'd', long, name = "DRIVE", action = clap::ArgAction::Append)]
        drive: Vec<String>,

        /// Maximum number of duplicate groups to show
        #[arg(short = 'n', long, name = "COUNT")]
        limit: Option<usize>,

        /// What duplicate files share: the name stem, the stem without resolution and codec tags, or the size
        #[arg(short = 'm', long = "match", value_enum, default_value_t = DuplicateMatch::Stem, name = "MODE")]
        match_mode: DuplicateMatch,

        /// Ignore files smaller than this size, for example "100M" or "1.5GB"
        #[arg(short = 'z', long, name = "SIZE", value_parser = parse_size_argument)]
        min_size: Option<u64>,

        /// Group same-size files by a BLAKE3 hash of their contents
        #[arg(short = 'H', long)]
        hash: bool,
    },

    /// Launch the local web dashboard
    Web {
        /// Interface to bind to (defaults to [web].host or 127.0.0.1)
        #[arg(short = 'H', long)]
        host: Option<String>,

        /// TCP port to listen on (defaults to [web].port or 7878)
        #[arg(short = 'p', long)]
        port: Option<u16>,

        /// Do not open the dashboard automatically in the default browser
        #[arg(short = 'n', long)]
        no_open: bool,

        /// Disable file move and trash endpoints for this session
        #[arg(short = 'R', long)]
        read_only: bool,
    },

    /// Generate shell completion scripts
    Completion {
        /// Shell to generate completion for
        #[arg(value_enum)]
        shell: Shell,

        /// Install the completion script to the appropriate location
        #[arg(short = 'I', long)]
        install: bool,
    },
}

/// Output format argument for CLI.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OutputFormatArg {
    /// List of paths without type or size information.
    List,
    /// File names only without full paths.
    Name,
    /// Files grouped by directory.
    Grouped,
    /// Detailed info format with file size.
    Info,
}

/// Sort order for volumes listing.
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum VolumeSortBy {
    /// Sort alphabetically by name (default).
    #[default]
    Name,
    /// Sort by total size.
    Size,
    /// Sort by number of files.
    Files,
}

/// Sort order for search results.
#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum SortBy {
    /// Sort alphabetically by name (default).
    #[default]
    Name,
    /// Sort by file size (largest first).
    Size,
}

/// Parse arguments and run the requested `filefind` search or subcommand.
fn main() -> Result<()> {
    let args = FileFindCli::parse();

    if let Some(Command::Completion { shell, install }) = &args.command {
        return generate_shell_completion(
            *shell,
            FileFindCli::command(),
            *install,
            args.verbose,
            env!("CARGO_BIN_NAME"),
        );
    }

    // Build the final config from user config and CLI args
    let user_config = UserConfig::load();
    let config = CliConfig::from_args_with_config(args, &user_config)?;

    if !config.color {
        colored::control::set_override(false);
    }

    if let Some(Command::Web {
        host,
        port,
        no_open,
        read_only,
    }) = &config.command
    {
        let launch_args = web::WebLaunchArgs {
            host: host.clone(),
            port: *port,
            no_open: *no_open,
            read_only: *read_only,
        };
        return web::run_web(&user_config, config.database_path.clone(), &launch_args);
    }

    let backend = QueryBackend::from_config(user_config, &config);

    // Handle subcommands
    match &config.command {
        Some(Command::Stats) => cli::show_stats(&backend),
        Some(Command::Volumes { sort }) => cli::list_volumes(&backend, sort.unwrap_or(VolumeSortBy::Name)),
        Some(Command::Duplicates {
            drive,
            limit,
            match_mode,
            min_size,
            hash,
        }) => {
            let request = DuplicatesRequest {
                drives: drive.clone(),
                limit: *limit,
                options: DuplicateOptions {
                    match_mode: *match_mode,
                    min_size: min_size.unwrap_or(0),
                },
                hash: *hash,
                verbose: config.verbose,
            };
            cli::show_duplicates(&backend, &request, &config.hyperlinks)
        }
        Some(Command::Web { .. } | Command::Completion { .. }) => unreachable!("Handled above"),
        None => cli::run_search(&config, &backend),
    }
}

/// Parse a human readable size such as "100M" or "1.5GB" for clap.
fn parse_size_argument(text: &str) -> Result<u64, String> {
    cli_tools_common::parse_size(text).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// Helper to parse CLI args from a string slice, prefixed with the binary name.
    fn parse(args: &[&str]) -> FileFindCli {
        let mut full_args = vec!["filefind"];
        full_args.extend_from_slice(args);
        FileFindCli::try_parse_from(full_args).expect("Failed to parse args")
    }

    /// Helper that expects parsing to fail.
    fn parse_err(args: &[&str]) {
        let mut full_args = vec!["filefind"];
        full_args.extend_from_slice(args);
        assert!(
            FileFindCli::try_parse_from(full_args).is_err(),
            "Expected parse to fail for args: {args:?}"
        );
    }

    // ── No arguments ──────────────────────────────────────────────

    #[test]
    fn test_no_args() {
        let cli = parse(&[]);
        assert_eq!(cli.patterns, [] as [std::string::String; 0]);
        assert!(cli.command.is_none());
        assert!(!cli.all);
        assert!(!cli.regex);
        assert!(!cli.case);
        assert!(!cli.files);
        assert!(!cli.dirs);
        assert!(!cli.verbose);
        assert!(!cli.exact);
        assert!(!cli.force);
        assert!(cli.move_to.is_none());
        assert!(cli.output.is_none());
        assert!(cli.sort.is_none());
        assert!(!cli.list);
        assert!(!cli.name);
        assert!(!cli.info);
        assert_eq!(cli.limit, 20);
        assert_eq!(cli.drive, [] as [std::string::String; 0]);
    }

    // ── Patterns ──────────────────────────────────────────────────

    #[test]
    fn test_single_pattern() {
        let cli = parse(&["myfile"]);
        assert_eq!(cli.patterns, vec!["myfile"]);
    }

    #[test]
    fn test_multiple_patterns() {
        let cli = parse(&["foo", "bar", "baz"]);
        assert_eq!(cli.patterns, vec!["foo", "bar", "baz"]);
    }

    #[test]
    fn test_glob_pattern() {
        let cli = parse(&["*.txt"]);
        assert_eq!(cli.patterns, vec!["*.txt"]);
    }

    #[test]
    fn test_dot_separated_pattern() {
        let cli = parse(&["some.name"]);
        assert_eq!(cli.patterns, vec!["some.name"]);
    }

    // ── Boolean flags ─────────────────────────────────────────────

    #[test]
    fn test_regex_flag_short() {
        let cli = parse(&["-r", "pattern"]);
        assert!(cli.regex);
    }

    #[test]
    fn test_regex_flag_long() {
        let cli = parse(&["--regex", "pattern"]);
        assert!(cli.regex);
    }

    #[test]
    fn test_case_flag() {
        let cli = parse(&["-c", "pattern"]);
        assert!(cli.case);
    }

    #[test]
    fn test_case_flag_long() {
        let cli = parse(&["--case", "pattern"]);
        assert!(cli.case);
    }

    #[test]
    fn test_files_only_flag() {
        let cli = parse(&["-f", "pattern"]);
        assert!(cli.files);
    }

    #[test]
    fn test_dirs_only_flag() {
        let cli = parse(&["-D", "pattern"]);
        assert!(cli.dirs);
    }

    #[test]
    fn test_verbose_flag() {
        let cli = parse(&["-v", "pattern"]);
        assert!(cli.verbose);
    }

    #[test]
    fn test_exact_flag() {
        let cli = parse(&["-e", "pattern"]);
        assert!(cli.exact);
    }

    #[test]
    fn test_all_flag() {
        let cli = parse(&["-a", "foo", "bar"]);
        assert!(cli.all);
    }

    #[test]
    fn test_combined_short_flags() {
        let cli = parse(&["-rcev", "pattern"]);
        assert!(cli.regex);
        assert!(cli.case);
        assert!(cli.exact);
        assert!(cli.verbose);
    }

    // ── Output format ─────────────────────────────────────────────

    #[test]
    fn test_list_output_shortcut() {
        let cli = parse(&["-l", "pattern"]);
        assert!(cli.list);
        assert!(cli.output.is_none());
    }

    #[test]
    fn test_name_output_shortcut() {
        let cli = parse(&["-N", "pattern"]);
        assert!(cli.name);
    }

    #[test]
    fn test_info_output_shortcut() {
        let cli = parse(&["-i", "pattern"]);
        assert!(cli.info);
    }

    #[test]
    fn test_output_list() {
        let cli = parse(&["--output", "list", "pattern"]);
        assert!(matches!(cli.output, Some(OutputFormatArg::List)));
    }

    #[test]
    fn test_output_grouped() {
        let cli = parse(&["--output", "grouped", "pattern"]);
        assert!(matches!(cli.output, Some(OutputFormatArg::Grouped)));
    }

    #[test]
    fn test_output_name() {
        let cli = parse(&["-o", "name", "pattern"]);
        assert!(matches!(cli.output, Some(OutputFormatArg::Name)));
    }

    #[test]
    fn test_output_info() {
        let cli = parse(&["-o", "info", "pattern"]);
        assert!(matches!(cli.output, Some(OutputFormatArg::Info)));
    }

    #[test]
    fn test_output_conflicts_with_list_shortcut() {
        parse_err(&["--output", "list", "-l", "pattern"]);
    }

    #[test]
    fn test_output_conflicts_with_name_shortcut() {
        parse_err(&["--output", "name", "-N", "pattern"]);
    }

    #[test]
    fn test_output_conflicts_with_info_shortcut() {
        parse_err(&["--output", "info", "-i", "pattern"]);
    }

    #[test]
    fn test_list_conflicts_with_name() {
        parse_err(&["-l", "-N", "pattern"]);
    }

    #[test]
    fn test_list_conflicts_with_info() {
        parse_err(&["-l", "-i", "pattern"]);
    }

    // ── Sort ──────────────────────────────────────────────────────

    #[test]
    fn test_sort_by_name() {
        let cli = parse(&["-s", "name", "pattern"]);
        assert!(matches!(cli.sort, Some(SortBy::Name)));
    }

    #[test]
    fn test_sort_by_size() {
        let cli = parse(&["--sort", "size", "pattern"]);
        assert!(matches!(cli.sort, Some(SortBy::Size)));
    }

    #[test]
    fn test_sort_default_is_none() {
        let cli = parse(&["pattern"]);
        assert!(cli.sort.is_none());
    }

    // ── Hyperlinks ────────────────────────────────────────────────

    #[test]
    fn test_links_mode_long() {
        let cli = parse(&["--links", "always", "pattern"]);
        assert!(matches!(cli.links, Some(HyperlinkMode::Always)));
    }

    #[test]
    fn test_links_mode_short() {
        let cli = parse(&["-L", "never", "pattern"]);
        assert!(matches!(cli.links, Some(HyperlinkMode::Never)));
    }

    #[test]
    fn test_links_mode_auto() {
        let cli = parse(&["--links", "auto", "pattern"]);
        assert!(matches!(cli.links, Some(HyperlinkMode::Auto)));
    }

    #[test]
    fn test_links_default_is_none() {
        let cli = parse(&["pattern"]);
        assert!(cli.links.is_none());
    }

    #[test]
    fn test_invalid_links_mode() {
        parse_err(&["--links", "sometimes", "pattern"]);
    }

    // ── Drive filter ──────────────────────────────────────────────

    #[test]
    fn test_single_drive_filter() {
        let cli = parse(&["-d", "C", "pattern"]);
        assert_eq!(cli.drive, vec!["C"]);
    }

    #[test]
    fn test_multiple_drive_filters() {
        let cli = parse(&["-d", "C", "-d", "D", "pattern"]);
        assert_eq!(cli.drive, vec!["C", "D"]);
    }

    #[test]
    fn test_drive_filter_with_colon() {
        let cli = parse(&["-d", "C:", "pattern"]);
        assert_eq!(cli.drive, vec!["C:"]);
    }

    // ── Limit ─────────────────────────────────────────────────────

    #[test]
    fn test_limit_default() {
        let cli = parse(&["pattern"]);
        assert_eq!(cli.limit, 20);
    }

    #[test]
    fn test_limit_custom() {
        let cli = parse(&["-n", "50", "pattern"]);
        assert_eq!(cli.limit, 50);
    }

    #[test]
    fn test_limit_long() {
        let cli = parse(&["--limit", "100", "pattern"]);
        assert_eq!(cli.limit, 100);
    }

    // ── Move ──────────────────────────────────────────────────────

    #[test]
    fn test_move_to() {
        let cli = parse(&["--move", "C:\\dest", "pattern"]);
        assert_eq!(cli.move_to, Some(PathBuf::from("C:\\dest")));
    }

    #[test]
    fn test_move_short() {
        let cli = parse(&["-m", "C:\\dest", "pattern"]);
        assert_eq!(cli.move_to, Some(PathBuf::from("C:\\dest")));
    }

    #[test]
    fn test_move_with_force() {
        let cli = parse(&["--move", "C:\\dest", "--force", "pattern"]);
        assert!(cli.force);
        assert!(cli.move_to.is_some());
    }

    #[test]
    fn test_force_requires_move() {
        parse_err(&["--force", "pattern"]);
    }

    #[test]
    fn test_move_conflicts_with_dirs() {
        parse_err(&["--move", "C:\\dest", "-D", "pattern"]);
    }

    // ── Subcommands ───────────────────────────────────────────────

    #[test]
    fn test_stats_subcommand() {
        let cli = parse(&["stats"]);
        assert!(matches!(cli.command, Some(Command::Stats)));
    }

    #[test]
    fn test_volumes_subcommand() {
        let cli = parse(&["volumes"]);
        assert!(matches!(cli.command, Some(Command::Volumes { sort: None })));
    }

    #[test]
    fn test_volumes_sort_by_size() {
        let cli = parse(&["volumes", "--sort", "size"]);
        match &cli.command {
            Some(Command::Volumes { sort }) => {
                assert!(matches!(sort, Some(VolumeSortBy::Size)));
            }
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    #[test]
    fn test_volumes_sort_by_files() {
        let cli = parse(&["volumes", "-s", "files"]);
        match &cli.command {
            Some(Command::Volumes { sort }) => {
                assert!(matches!(sort, Some(VolumeSortBy::Files)));
            }
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    #[test]
    fn test_volumes_sort_default_missing_value() {
        let cli = parse(&["volumes", "-s"]);
        match &cli.command {
            Some(Command::Volumes { sort }) => {
                assert!(matches!(sort, Some(VolumeSortBy::Size)));
            }
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    #[test]
    fn test_completion_subcommand_bash() {
        let cli = parse(&["completion", "bash"]);
        assert!(matches!(
            cli.command,
            Some(Command::Completion {
                shell: Shell::Bash,
                install: false
            })
        ));
    }

    #[test]
    fn test_completion_subcommand_with_install() {
        let cli = parse(&["completion", "powershell", "--install"]);
        match &cli.command {
            Some(Command::Completion { shell, install }) => {
                assert!(matches!(shell, Shell::PowerShell));
                assert!(install);
            }
            other => panic!("Expected Completion command, got {other:?}"),
        }
    }

    // ── Duplicates subcommand ─────────────────────────────────────

    #[test]
    fn test_duplicates_subcommand() {
        let cli = parse(&["duplicates"]);
        assert!(matches!(
            cli.command,
            Some(Command::Duplicates {
                drive,
                limit: None,
                match_mode: DuplicateMatch::Stem,
                min_size: None,
                hash: false,
            }) if drive.is_empty()
        ));
    }

    #[test]
    fn test_duplicates_with_drive_filter() {
        let cli = parse(&["duplicates", "-d", "C"]);
        match &cli.command {
            Some(Command::Duplicates { drive, limit, .. }) => {
                assert_eq!(drive, &["C"]);
                assert!(limit.is_none());
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_with_multiple_drives() {
        let cli = parse(&["duplicates", "-d", "C", "-d", "D"]);
        match &cli.command {
            Some(Command::Duplicates { drive, .. }) => {
                assert_eq!(drive, &["C", "D"]);
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_with_match_mode_min_size_and_hash() {
        let cli = parse(&["duplicates", "-m", "normalized", "-z", "100M", "-H"]);
        match &cli.command {
            Some(Command::Duplicates {
                match_mode,
                min_size,
                hash,
                ..
            }) => {
                assert_eq!(*match_mode, DuplicateMatch::Normalized);
                assert_eq!(*min_size, Some(100_000_000));
                assert!(*hash);
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_rejects_an_invalid_min_size() {
        assert!(FileFindCli::try_parse_from(["filefind", "duplicates", "-z", "lots"]).is_err());
    }

    #[test]
    fn test_duplicates_with_limit() {
        let cli = parse(&["duplicates", "-n", "10"]);
        match &cli.command {
            Some(Command::Duplicates { limit, .. }) => {
                assert_eq!(*limit, Some(10));
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_with_long_limit() {
        let cli = parse(&["duplicates", "--limit", "50"]);
        match &cli.command {
            Some(Command::Duplicates { limit, .. }) => {
                assert_eq!(*limit, Some(50));
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_with_verbose() {
        let cli = parse(&["duplicates", "-v"]);
        assert!(cli.verbose);
        assert!(matches!(cli.command, Some(Command::Duplicates { .. })));
    }

    #[test]
    fn test_duplicates_with_all_options() {
        let cli = parse(&["duplicates", "-d", "C", "-n", "5", "-v"]);
        assert!(cli.verbose);
        match &cli.command {
            Some(Command::Duplicates { drive, limit, .. }) => {
                assert_eq!(drive, &["C"]);
                assert_eq!(*limit, Some(5));
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_duplicates_with_long_flags() {
        let cli = parse(&["duplicates", "--drive", "D", "--limit", "20", "--verbose"]);
        assert!(cli.verbose);
        match &cli.command {
            Some(Command::Duplicates { drive, limit, .. }) => {
                assert_eq!(drive, &["D"]);
                assert_eq!(*limit, Some(20));
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_verbose_after_completion_subcommand() {
        let cli = parse(&["completion", "bash", "--verbose"]);
        assert!(cli.verbose);
        assert!(matches!(
            cli.command,
            Some(Command::Completion {
                shell: Shell::Bash,
                install: false
            })
        ));
    }

    #[test]
    fn test_duplicates_default_limit_is_none() {
        let cli = parse(&["duplicates"]);
        match &cli.command {
            Some(Command::Duplicates { limit, .. }) => {
                assert!(limit.is_none());
            }
            other => panic!("Expected Duplicates command, got {other:?}"),
        }
    }

    #[test]
    fn test_web_subcommand_defaults() {
        let cli = parse(&["web"]);
        match &cli.command {
            Some(Command::Web {
                host,
                port,
                no_open,
                read_only,
            }) => {
                assert!(host.is_none());
                assert!(port.is_none());
                assert!(!no_open);
                assert!(!read_only);
            }
            other => panic!("Expected Web command, got {other:?}"),
        }
    }

    #[test]
    fn test_web_subcommand_short_and_long_flags() {
        let cli = parse(&["web", "-H", "127.0.0.1", "-p", "8080", "-n", "-R"]);
        match &cli.command {
            Some(Command::Web {
                host,
                port,
                no_open,
                read_only,
            }) => {
                assert_eq!(host.as_deref(), Some("127.0.0.1"));
                assert_eq!(*port, Some(8080));
                assert!(*no_open);
                assert!(*read_only);
            }
            other => panic!("Expected Web command, got {other:?}"),
        }

        let cli_long = parse(&[
            "web",
            "--host",
            "localhost",
            "--port",
            "9090",
            "--no-open",
            "--read-only",
        ]);
        match &cli_long.command {
            Some(Command::Web {
                host,
                port,
                no_open,
                read_only,
            }) => {
                assert_eq!(host.as_deref(), Some("localhost"));
                assert_eq!(*port, Some(9090));
                assert!(*no_open);
                assert!(*read_only);
            }
            other => panic!("Expected Web command, got {other:?}"),
        }
    }

    // ── Invalid args ──────────────────────────────────────────────

    #[test]
    fn test_invalid_output_format() {
        parse_err(&["--output", "invalid", "pattern"]);
    }

    #[test]
    fn test_invalid_sort() {
        parse_err(&["--sort", "invalid", "pattern"]);
    }

    // ── Verify command_factory ─────────────────────────────────────

    #[test]
    fn test_command_factory_debug_assert() {
        // Ensures the clap configuration is internally consistent
        FileFindCli::command().debug_assert();
    }
}

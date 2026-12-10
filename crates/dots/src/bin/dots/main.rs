//! dots - Rename files to use dot formatting.
//!
//! This CLI tool renames files using dot-separated formatting,
//! with support for various transformations like date reordering,
//! prefix/suffix addition, and pattern-based replacements.

mod config;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use cli_tools_common::CompletionArgs;

use cli_tools_dots::DotRename;

/// Command-line arguments for `dots`.
#[derive(Parser)]
#[command(author, version = cli_tools_version::VERSION_INFO, name = env!("CARGO_BIN_NAME"), about = "Rename files to use dot formatting")]
struct DotsCli {
    /// Subcommand to run instead of the default action.
    #[command(subcommand)]
    command: Option<Command>,

    /// Optional input directory or file
    #[arg(value_hint = clap::ValueHint::AnyPath, global = true)]
    path: Option<PathBuf>,

    /// Convert casing
    #[arg(short = 'c', long, global = true)]
    case: bool,

    /// Enable debug prints
    #[arg(short = 'D', long, global = true)]
    debug: bool,

    /// Rename directories
    #[arg(short = 'd', long, global = true)]
    directory: bool,

    /// Overwrite existing files
    #[arg(short = 'f', long, global = true)]
    force: bool,

    /// Include files that match the given pattern
    #[arg(short = 'n', long, num_args = 1, action = clap::ArgAction::Append, name = "INCLUDE", global = true)]
    include: Vec<String>,

    /// Exclude files that match the given pattern
    #[arg(short = 'e', long, num_args = 1, action = clap::ArgAction::Append, name = "EXCLUDE", global = true)]
    exclude: Vec<String>,

    /// Increment conflicting file name with running index
    #[arg(short = 'i', long, global = true)]
    increment: bool,

    /// Only print changes without renaming files
    #[arg(short = 'p', long, global = true)]
    print: bool,

    /// Recurse into subdirectories
    #[arg(short = 'r', long, global = true)]
    recurse: bool,

    /// Append prefix to the start
    #[arg(short = 'x', long)]
    prefix: Option<String>,

    /// Prefix files with directory name
    #[arg(short = 'b', long, conflicts_with = "prefix")]
    prefix_dir: bool,

    /// Force prefix name to the start
    #[arg(short = 'B', long, conflicts_with = "prefix")]
    prefix_dir_start: bool,

    /// Prefix subdirectory files with their directory name
    #[arg(short = 'R', long, conflicts_with = "prefix")]
    prefix_dir_recursive: bool,

    /// Suffix files with directory name
    #[arg(short = 'j', long, conflicts_with = "suffix")]
    suffix_dir: bool,

    /// Suffix subdirectory files with their directory name
    #[arg(short = 'J', long, conflicts_with = "suffix")]
    suffix_dir_recursive: bool,

    /// Append suffix to the end
    #[arg(short = 'u', long)]
    suffix: Option<String>,

    /// Substitute pattern with replacement in filenames
    #[arg(short = 's', long, num_args = 2, action = clap::ArgAction::Append, value_names = ["PATTERN", "REPLACEMENT"], global = true)]
    substitute: Vec<String>,

    /// Remove random strings
    #[arg(short = 'm', long, global = true)]
    random: bool,

    /// Remove pattern from filenames
    #[arg(short = 'z', long, num_args = 1, action = clap::ArgAction::Append, name = "PATTERN", global = true)]
    remove: Vec<String>,

    /// Substitute regex pattern with replacement in filenames
    #[arg(short = 'g', long, num_args = 2, action = clap::ArgAction::Append, value_names = ["PATTERN", "REPLACEMENT"], global = true)]
    regex: Vec<String>,

    /// Assume year is last in short dates
    #[arg(short = 'y', long, global = true)]
    year: bool,

    /// Print verbose output
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
}

/// Subcommands for `dots`.
#[derive(Subcommand)]
enum Command {
    /// Prefix files with a name or parent directory name
    #[command(name = "prefix")]
    Prefix {
        /// Input directory
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: Option<PathBuf>,

        /// Prefix name (if not specified, uses parent directory name)
        #[arg(short = 'x', long)]
        name: Option<String>,

        /// Force prefix to always be at the start of the filename
        #[arg(short = 'S', long)]
        start: bool,

        /// Use each file's subdirectory name as prefix
        #[arg(short = 'R', long)]
        recursive: bool,
    },

    /// Suffix files with a name or parent directory name
    #[command(name = "suffix")]
    Suffix {
        /// Input directory
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: Option<PathBuf>,

        /// Suffix name (if not specified, uses parent directory name)
        #[arg(short = 'x', long)]
        name: Option<String>,

        /// Use each file's subdirectory name as suffix
        #[arg(short = 'R', long)]
        recursive: bool,
    },

    /// Generate shell completion script
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

impl DotsCli {
    /// Apply subcommand options to the main args.
    fn apply_subcommand(&mut self) {
        match &self.command {
            Some(Command::Prefix {
                path,
                name,
                start,
                recursive,
            }) => {
                if path.is_some() {
                    self.path = path.clone();
                }
                if let Some(prefix_name) = name {
                    self.prefix = Some(prefix_name.clone());
                } else if *recursive {
                    self.prefix_dir_recursive = true;
                } else {
                    self.prefix_dir = true;
                }
                if *start {
                    self.prefix_dir_start = true;
                }
            }
            Some(Command::Suffix { path, name, recursive }) => {
                if path.is_some() {
                    self.path = path.clone();
                }
                if let Some(suffix_name) = name {
                    self.suffix = Some(suffix_name.clone());
                } else if *recursive {
                    self.suffix_dir_recursive = true;
                } else {
                    self.suffix_dir = true;
                }
            }
            Some(Command::Completion { .. }) | None => {}
        }
    }

    /// Build the config and run the rename operation.
    fn run(self) -> Result<()> {
        let path_given = self.path.is_some();
        let root = cli_tools_common::resolve_input_path_preserving_symlink(self.path.as_deref())?;
        let config = crate::config::build_config(&self)?;

        let mut dots = DotRename::new(root, config, path_given);
        let result = dots.run();
        for warning in filefind_common::enqueue_default(&dots.take_path_changes()) {
            cli_tools_common::print_yellow!("Could not update the filefind index: {warning}");
        }
        result
    }
}

/// Parse arguments and run `dots` renaming or completion generation.
fn main() -> Result<()> {
    let mut cli = DotsCli::parse();
    cli.apply_subcommand();
    if let Some(Command::Completion(completion)) = &cli.command {
        completion.generate::<DotsCli>(cli.verbose, env!("CARGO_BIN_NAME"))
    } else {
        cli.run()
    }
}

#[cfg(test)]
mod test_dots_cli_parsing {
    use super::*;
    use clap::CommandFactory;
    use clap_complete::Shell;

    #[test]
    fn parses_defaults() {
        let cli = DotsCli::try_parse_from(["dots"]).expect("default arguments should parse");

        assert!(cli.command.is_none());
        assert!(cli.path.is_none());
        assert!(!cli.case);
        assert!(!cli.debug);
        assert!(!cli.directory);
        assert!(!cli.force);
        assert!(!cli.increment);
        assert!(!cli.print);
        assert!(!cli.recurse);
        assert!(!cli.random);
        assert!(!cli.year);
        assert!(!cli.verbose);
        assert_eq!(cli.include, [] as [String; 0]);
        assert_eq!(cli.exclude, [] as [String; 0]);
        assert_eq!(cli.substitute, [] as [String; 0]);
        assert_eq!(cli.remove, [] as [String; 0]);
        assert_eq!(cli.regex, [] as [String; 0]);
    }

    #[test]
    fn parses_repeated_transform_arguments() {
        let cli = DotsCli::try_parse_from([
            "dots",
            "-n",
            "first",
            "-n",
            "second",
            "-e",
            "skip",
            "-s",
            "old",
            "new",
            "-s",
            "x",
            "y",
            "-z",
            "remove-one",
            "-z",
            "remove-two",
            "-g",
            "a+",
            "replacement",
        ])
        .expect("repeated transform arguments should parse");

        assert_eq!(cli.include, vec!["first", "second"]);
        assert_eq!(cli.exclude, vec!["skip"]);
        assert_eq!(cli.substitute, vec!["old", "new", "x", "y"]);
        assert_eq!(cli.remove, vec!["remove-one", "remove-two"]);
        assert_eq!(cli.regex, vec!["a+", "replacement"]);
    }

    #[test]
    fn rejects_incomplete_pair_arguments() {
        assert!(DotsCli::try_parse_from(["dots", "--substitute", "old"]).is_err());
        assert!(DotsCli::try_parse_from(["dots", "--regex", "pattern"]).is_err());
    }

    #[test]
    fn rejects_conflicting_prefix_and_suffix_modes() {
        assert!(DotsCli::try_parse_from(["dots", "--prefix", "name", "--prefix-dir"]).is_err());
        assert!(DotsCli::try_parse_from(["dots", "--suffix", "name", "--suffix-dir"]).is_err());
    }

    #[test]
    fn parses_completion_command() {
        let cli = DotsCli::try_parse_from(["dots", "completion", "bash", "--install"])
            .expect("completion command should parse");

        assert!(matches!(
            cli.command,
            Some(Command::Completion(CompletionArgs {
                shell: Shell::Bash,
                install: true
            }))
        ));
    }

    #[test]
    fn clap_command_is_valid() {
        DotsCli::command().debug_assert();
    }
}

#[cfg(test)]
mod test_apply_subcommand {
    use super::*;

    #[test]
    fn applies_named_prefix_and_start_mode() {
        let mut cli = DotsCli::try_parse_from(["dots", "prefix", "folder", "--name", "Series", "--start"])
            .expect("prefix command should parse");

        cli.apply_subcommand();

        assert_eq!(cli.path, Some(PathBuf::from("folder")));
        assert_eq!(cli.prefix.as_deref(), Some("Series"));
        assert!(cli.prefix_dir_start);
        assert!(!cli.prefix_dir);
    }

    #[test]
    fn applies_directory_and_recursive_prefix_modes() {
        let mut directory =
            DotsCli::try_parse_from(["dots", "prefix", "folder"]).expect("directory prefix should parse");
        directory.apply_subcommand();
        assert!(directory.prefix_dir);

        let mut recursive = DotsCli::try_parse_from(["dots", "prefix", "folder", "--recursive"])
            .expect("recursive prefix should parse");
        recursive.apply_subcommand();
        assert!(recursive.prefix_dir_recursive);
        assert!(!recursive.prefix_dir);
    }

    #[test]
    fn applies_named_and_recursive_suffix_modes() {
        let mut named = DotsCli::try_parse_from(["dots", "suffix", "folder", "--name", "Extra"])
            .expect("named suffix should parse");
        named.apply_subcommand();
        assert_eq!(named.suffix.as_deref(), Some("Extra"));

        let mut recursive = DotsCli::try_parse_from(["dots", "suffix", "folder", "--recursive"])
            .expect("recursive suffix should parse");
        recursive.apply_subcommand();
        assert!(recursive.suffix_dir_recursive);
        assert!(!recursive.suffix_dir);
    }

    #[test]
    fn no_subcommand_leaves_operational_fields_unchanged() {
        let mut cli =
            DotsCli::try_parse_from(["dots", "--prefix", "existing"]).expect("ordinary arguments should parse");
        cli.apply_subcommand();

        assert_eq!(cli.prefix.as_deref(), Some("existing"));
        assert!(cli.path.is_none());
    }
}

//! rsorder - Check and fix the order of items in Rust source files.
//!
//! Reports every item that comes after an item it should precede,
//! following the order in `.agents/rules/code-organization.md`,
//! and moves the items into place with `--fix`.
//!
//! This module defines the command line arguments and the entry point.
//! The configuration lives in [`config`], and file discovery and the check and fix runs in [`cli`].

mod cli;
mod config;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use cli_tools_common::{CompletionArgs, print_error};

/// Command line arguments for `rsorder`.
#[derive(Parser)]
#[command(
    author,
    version = cli_tools_version::VERSION_INFO,
    name = env!("CARGO_BIN_NAME"),
    about = "Check and fix the order of items in Rust source files"
)]
pub struct Args {
    /// Subcommand to run instead of the default action.
    #[command(subcommand)]
    command: Option<RsorderCommand>,

    /// Rust files or directories to check. Defaults to the current directory
    #[arg(value_hint = clap::ValueHint::AnyPath)]
    paths: Vec<PathBuf>,

    /// Move misplaced items into place
    #[arg(short, long)]
    fix: bool,

    /// Skip paths containing this directory or file path, in addition to "target"
    #[arg(short = 'x', long, num_args = 1, action = clap::ArgAction::Append, value_name = "PATH")]
    exclude: Vec<String>,

    /// Do not skip paths ignored by git
    #[arg(short, long)]
    no_ignore: bool,

    /// Warn when a file exceeds this many non-test lines (default: 1000, 0 disables)
    #[arg(short = 'l', long, value_name = "LINES")]
    max_lines: Option<usize>,

    /// Skip docstring, `# Errors`, and member-doc consistency warnings
    #[arg(short = 'd', long)]
    no_docs: bool,

    /// Disable all non-order warnings
    #[arg(short = 'W', long, conflicts_with = "deny_warnings")]
    no_warnings: bool,

    /// Treat warnings as errors and exit with 1 when any are found
    #[arg(short = 'D', long)]
    deny_warnings: bool,

    /// Only print violations and errors
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,

    /// Print every processed file
    #[arg(short, long, global = true)]
    verbose: bool,
}

/// Subcommands for `rsorder`.
#[derive(Subcommand)]
enum RsorderCommand {
    /// Generate shell completion script
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

/// Parse command line arguments and run the check or fix.
///
/// Exits with 1 when the check finds violations or a file fails, and with 2 when the run cannot start.
fn main() -> ExitCode {
    let args = Args::parse();
    let result = if let Some(RsorderCommand::Completion(completion)) = &args.command {
        completion
            .generate::<Args>(args.verbose, env!("CARGO_BIN_NAME"))
            .map(|()| ExitCode::SUCCESS)
    } else {
        config::Config::from_args(&args).and_then(|config| cli::run(&config))
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            print_error!("{error:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod test_args {
    use super::*;

    #[test]
    fn parses_defaults() {
        let args = Args::try_parse_from(["rsorder"]).unwrap();
        assert!(args.command.is_none());
        assert_eq!(args.paths, [] as [PathBuf; 0]);
        assert!(!args.fix);
        assert_eq!(args.exclude, [] as [String; 0]);
        assert!(!args.no_ignore);
        assert_eq!(args.max_lines, None);
        assert!(!args.no_docs);
        assert!(!args.no_warnings);
        assert!(!args.deny_warnings);
    }

    #[test]
    fn parses_short_flags() {
        let args = Args::try_parse_from([
            "rsorder", "-f", "-n", "-l", "500", "-d", "-D", "-x", "fixtures", "-x", "vendor", "-q", "src",
        ])
        .unwrap();
        assert!(args.fix);
        assert!(args.no_ignore);
        assert_eq!(args.max_lines, Some(500));
        assert!(args.no_docs);
        assert!(args.deny_warnings);
        assert!(args.quiet);
        assert_eq!(args.exclude, ["fixtures", "vendor"]);
        assert_eq!(args.paths, [PathBuf::from("src")]);
    }

    #[test]
    fn quiet_and_verbose_conflict() {
        assert!(Args::try_parse_from(["rsorder", "-q", "-v"]).is_err());
    }

    #[test]
    fn no_warnings_and_deny_warnings_conflict() {
        assert!(Args::try_parse_from(["rsorder", "-W", "-D"]).is_err());
    }
}

//! Command line entry point of `filemove`.
//!
//! Defines the arguments and subcommands, and dispatches to the transfer in [`run`],
//! the running queue in [`queue`], or the drive list in [`drives`].

mod drives;
mod prompt;
mod queue;
mod reporter;
mod run;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use cli_tools_common::CompletionArgs;

#[cfg(windows)]
use cli_tools_filemove::config::BypassKey;
use cli_tools_filemove::config::FilemoveConfig;
#[cfg(windows)]
use cli_tools_filemove::explorer::{ExplorerIntegration, ExplorerScope};
use cli_tools_filemove::{ConflictPolicy, JobCommand, Operation, TransferOptions, VerifyMode};

/// Command line arguments of `filemove`.
#[derive(Parser)]
#[command(author, version = cli_tools_version::VERSION_INFO, name = env!("CARGO_BIN_NAME"), about = "Copy and move files in parallel with verification")]
struct FilemoveArgs {
    /// What to do.
    #[command(subcommand)]
    command: FilemoveCommand,

    /// Print every transferred file
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
}

/// Arguments of a transfer.
#[derive(Args)]
struct TransferArgs {
    /// Files and directories to transfer, and last the directory that receives them, created when it is missing
    #[arg(value_name = "PATH", value_hint = clap::ValueHint::AnyPath, required = true)]
    paths: Vec<PathBuf>,

    /// How the files are transferred.
    #[command(flatten)]
    options: OptionArgs,

    /// Read more sources from a file, one per line
    #[arg(short = 'l', long, value_name = "FILE", value_hint = clap::ValueHint::FilePath)]
    list: Option<PathBuf>,

    /// Run here with progress bars instead of in the queue of the window
    #[arg(short = 'g', long)]
    no_gui: bool,

    /// Show what would happen without changing anything
    #[arg(short = 'p', long)]
    print: bool,
}

/// Arguments of a paste.
#[cfg(windows)]
#[derive(Args)]
struct PasteArgs {
    /// Directory that receives the files
    #[arg(value_name = "TARGET", value_hint = clap::ValueHint::DirPath)]
    target: PathBuf,

    /// How the files are transferred.
    #[command(flatten)]
    options: OptionArgs,

    /// Run here with progress bars instead of in the queue of the window
    #[arg(short = 'g', long)]
    no_gui: bool,
}

/// Arguments of the registration in Explorer.
#[cfg(windows)]
#[derive(Args)]
struct RegisterArgs {
    /// Add only the context menu entries, and leave pastes and drops to Explorer
    #[arg(short = 'm', long)]
    menu_only: bool,
}

/// The job that a command is for.
#[derive(Args)]
struct JobArgs {
    /// Number of the job, as shown by "filemove jobs"
    #[arg(value_name = "JOB")]
    job: u64,
}

/// The paths of a transfer, told apart.
struct TransferPaths {
    /// Files and directories to transfer.
    sources: Vec<PathBuf>,
    /// Directory that receives them.
    target: PathBuf,
}

/// Arguments that replace settings of the user config.
#[derive(Args)]
struct OptionArgs {
    /// Verification after each file
    #[arg(short = 'V', long, value_name = "MODE")]
    verify: Option<VerifyMode>,

    /// What to do when a target already exists
    #[arg(short = 'c', long, value_name = "POLICY")]
    conflict: Option<ConflictPolicy>,

    /// Number of threads for small files
    #[arg(short = 't', long, value_name = "COUNT")]
    threads: Option<NonZeroUsize>,

    /// Never ask, and skip a file where the conflict policy is to ask
    #[arg(short = 'u', long)]
    unattended: bool,
}

/// Subcommands of `filemove`.
#[derive(Subcommand)]
enum FilemoveCommand {
    /// Copy files and directories into a directory
    #[command(override_usage = "filemove copy [OPTIONS] <SOURCE>... <TARGET>")]
    Copy(TransferArgs),

    /// Move files and directories into a directory
    #[command(override_usage = "filemove move [OPTIONS] <SOURCE>... <TARGET>")]
    Move(TransferArgs),

    /// Copy or move the files on the clipboard into a directory, as they were copied or cut
    #[cfg(windows)]
    Paste(PasteArgs),

    /// List the drives with their types
    Drives,

    /// List the jobs of the running queue
    Jobs,

    /// Pause a job of the running queue
    Pause(JobArgs),

    /// Continue a job that is paused, was cancelled, or failed
    Resume(JobArgs),

    /// Stop a job of the running queue
    Cancel(JobArgs),

    /// Let filemove perform the pastes and drops of Explorer, and add it to the context menu
    #[cfg(windows)]
    Register(RegisterArgs),

    /// Remove filemove from Explorer again
    #[cfg(windows)]
    Unregister,

    /// Generate shell completion script
    #[command(name = "completion")]
    Completion(CompletionArgs),
}

impl TransferArgs {
    /// Take the last path as the target and the others as the sources.
    fn split_paths(&self) -> Result<TransferPaths> {
        match self.paths.split_last() {
            Some((target, sources)) if !sources.is_empty() || self.list.is_some() => Ok(TransferPaths {
                sources: sources.to_vec(),
                target: target.clone(),
            }),
            _ => anyhow::bail!("Give at least one source and the target directory"),
        }
    }
}

impl OptionArgs {
    /// Combine the arguments with the user config.
    fn resolve(&self, config: &FilemoveConfig) -> TransferOptions {
        let defaults = config.transfer_options();
        TransferOptions {
            verify: self.verify.unwrap_or(defaults.verify),
            conflict: self.conflict.unwrap_or(defaults.conflict),
            threads: self.threads.or(defaults.threads),
            unattended: self.unattended || defaults.unattended,
            streams: defaults.streams,
        }
    }
}

/// Parse the arguments and run the subcommand.
fn main() -> Result<ExitCode> {
    let args = FilemoveArgs::parse();
    match &args.command {
        FilemoveCommand::Completion(completion) => {
            completion.generate::<FilemoveArgs>(args.verbose, env!("CARGO_BIN_NAME"))?;
            Ok(ExitCode::SUCCESS)
        }
        FilemoveCommand::Drives => {
            drives::print_drives(&FilemoveConfig::load()?);
            Ok(ExitCode::SUCCESS)
        }
        FilemoveCommand::Jobs => queue::print_jobs().map(|()| ExitCode::SUCCESS),
        FilemoveCommand::Pause(args) => queue::control(args.job, JobCommand::Pause).map(|()| ExitCode::SUCCESS),
        FilemoveCommand::Resume(args) => queue::control(args.job, JobCommand::Resume).map(|()| ExitCode::SUCCESS),
        FilemoveCommand::Cancel(args) => queue::control(args.job, JobCommand::Cancel).map(|()| ExitCode::SUCCESS),
        #[cfg(windows)]
        FilemoveCommand::Register(args) => {
            let (scope, message) = if args.menu_only {
                (ExplorerScope::Menu, "Added filemove to the context menu of Explorer")
            } else {
                (ExplorerScope::Full, "Explorer now copies and moves with filemove")
            };
            ExplorerIntegration::new()?.set(scope, FilemoveConfig::load()?.bypass_key)?;
            println!("{message}");
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(windows)]
        FilemoveCommand::Unregister => {
            ExplorerIntegration::new()?.set(ExplorerScope::Off, BypassKey::Off)?;
            println!("Removed filemove from Explorer");
            Ok(ExitCode::SUCCESS)
        }
        FilemoveCommand::Copy(transfer) => run::transfer(Operation::Copy, transfer, args.verbose),
        #[cfg(windows)]
        FilemoveCommand::Paste(paste) => run::paste(paste, args.verbose),
        FilemoveCommand::Move(transfer) => run::transfer(Operation::Move, transfer, args.verbose),
    }
}

#[cfg(test)]
mod test_arguments {
    use clap::CommandFactory;

    use super::*;

    /// Parse the arguments of a transfer.
    fn parse(arguments: &[&str]) -> Result<TransferArgs, clap::Error> {
        let arguments = std::iter::once(&"filemove").chain(arguments);
        match FilemoveArgs::try_parse_from(arguments)?.command {
            FilemoveCommand::Copy(transfer) | FilemoveCommand::Move(transfer) => Ok(transfer),
            _ => unreachable!("only transfers are parsed here"),
        }
    }

    #[test]
    fn the_command_definition_is_valid() {
        FilemoveArgs::command().debug_assert();
    }

    #[test]
    fn the_last_path_is_the_target() {
        let transfer = parse(&["copy", "one", "two", "target", "-u"]).unwrap();
        let paths = transfer.split_paths().unwrap();
        assert_eq!(paths.sources, [PathBuf::from("one"), PathBuf::from("two")]);
        assert_eq!(paths.target, PathBuf::from("target"));
        assert!(transfer.options.unattended);
    }

    #[test]
    fn a_list_replaces_the_sources() {
        let transfer = parse(&["move", "-l", "list.txt", "target"]).unwrap();
        let paths = transfer.split_paths().unwrap();
        assert_eq!(paths.sources, Vec::<PathBuf>::new());
        assert_eq!(paths.target, PathBuf::from("target"));
        assert!(parse(&["move", "target"]).unwrap().split_paths().is_err());
        assert!(parse(&["move"]).is_err());
    }

    #[test]
    fn arguments_win_over_the_config() {
        let config = FilemoveConfig {
            verify: VerifyMode::Size,
            conflict: ConflictPolicy::Skip,
            unattended: true,
            threads: NonZeroUsize::new(2),
            ..FilemoveConfig::default()
        };
        let plain = parse(&["copy", "a", "b"]).unwrap().options.resolve(&config);
        assert_eq!(plain, config.transfer_options());

        let changed = parse(&["copy", "a", "b", "-V", "none", "-c", "older", "-t", "8"]).unwrap();
        let options = changed.options.resolve(&config);
        assert_eq!(options.verify, VerifyMode::None);
        assert_eq!(options.conflict, ConflictPolicy::Older);
        assert_eq!(options.threads, NonZeroUsize::new(8));
        assert!(options.unattended);
        assert!(parse(&["copy", "a", "b", "-t", "0"]).is_err());
    }
}

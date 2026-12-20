//! Parallel task runner driven by an `xtask.toml` task file.
//!
//! The task file declares project flags,
//! named conditions, scopes, and a graph of tasks with dependencies, priorities, and exclusive resource locks.
//! The runner schedules the enabled tasks in parallel, streams their output live,
//! writes a log per task, and ends with a failure recap and a one line result.
//!
//! The `xtask` binary runs any task file with command tasks.
//! A project that needs Rust setup code builds its own small binary on this library
//! and registers that code as builtins:
//!
//! ```no_run
//! use std::path::Path;
//!
//! use cli_tools_xtask::{Runner, TaskActionResult, TaskContext};
//!
//! fn prepare_device(context: &TaskContext, _log_path: &Path) -> anyhow::Result<TaskActionResult> {
//!     context.set_variable("DEVICE_ID", vec!["emulator-5554".to_owned()]);
//!     Ok(if context.dry_run { TaskActionResult::DryRun } else { TaskActionResult::Passed })
//! }
//!
//! fn main() -> std::process::ExitCode {
//!     Runner::new().builtin("prepare-device", prepare_device).run()
//! }
//! ```

#![cfg_attr(test, allow(clippy::panic_in_result_fn))]

pub mod clean;

mod builtin;
mod cli;
mod condition;
mod config;
mod flag_usage;
mod help;
mod listing;
mod preset;
mod process;
mod runner;
mod scheduler;
mod selection;
mod ui;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use clap_complete::Shell;
use cli_tools_common::path_to_slash_string;

pub use cli_tools_common::{
    ColorEnv, ColorStyle, colors_enabled_for_stderr, colors_enabled_for_stdout, init_colors, print_bold, print_cyan,
    print_dimmed, print_error, print_green, print_magenta, print_magenta_bold, print_note, print_red_bold,
    print_warning, print_yellow, print_yellow_bold,
};

pub use crate::builtin::Builtin;
pub use crate::cli::RunOptions;
pub use crate::config::{TASK_FILE_NAME, TaskFile, TaskFileLocation, find_task_file};
pub use crate::process::{CommandOutput, CommandSpec, command_exists, find_command, require_command, run_capture};
pub use crate::scheduler::{TaskActionResult, TaskContext};

use crate::cli::{
    CleanArgs, ColorMode, EnvSnapshot, OutputMode, ResolvedOutputMode, UserConfig, XtaskCommand, find_config_argument,
    parse_args,
};
use crate::preset::ProjectTasks;
use crate::ui::StylePalette;

/// Environment variable set when the generic binary hands a run over to a project runner.
pub(crate) const DELEGATED_ENV: &str = "XTASK_DELEGATED";

/// Configures and starts a task run.
#[derive(Default)]
pub struct Runner {
    builtins: BTreeMap<String, Arc<dyn Builtin>>,
    variables: BTreeMap<String, Arc<VariableProvider>>,
    delegate: bool,
}

/// Computes the values of a variable once before the run, given the project root.
type VariableProvider = dyn Fn(&Path) -> Result<Vec<String>> + Send + Sync;

impl Runner {
    /// Create a runner without builtins.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand the run over to the project runner named by `runner` in the task file's `[settings]`.
    ///
    /// The generic `xtask` binary enables this, so a project with builtins can still be run with plain `xtask`.
    #[must_use]
    pub const fn with_delegation(mut self) -> Self {
        self.delegate = true;
        self
    }

    /// Register a Rust implementation for tasks with `builtin = "<name>"`.
    #[must_use]
    pub fn builtin(mut self, name: impl Into<String>, builtin: impl Builtin + 'static) -> Self {
        self.builtins.insert(name.into(), Arc::new(builtin));
        self
    }

    /// Register a variable whose values are computed once before the run, for `${NAME}` expansion.
    ///
    /// An argument that is exactly `${NAME}` expands to every value as separate arguments.
    #[must_use]
    pub fn variable<F>(mut self, name: impl Into<String>, provider: F) -> Self
    where
        F: Fn(&Path) -> Result<Vec<String>> + Send + Sync + 'static,
    {
        self.variables.insert(name.into(), Arc::new(provider));
        self
    }

    /// Run with the process arguments and print errors, returning the exit code.
    pub fn run(self) -> ExitCode {
        let argv: Vec<OsString> = std::env::args_os().collect();
        match self.run_with_args(&argv) {
            Ok(code) => code,
            Err(error) => {
                cli_tools_common::print_error!("{error:#}");
                ExitCode::FAILURE
            }
        }
    }

    /// Run with the given arguments, where the first one is the program name.
    ///
    /// # Errors
    ///
    /// Returns an error if the task file is missing or invalid, or the run cannot start.
    pub fn run_with_args(&self, argv: &[OsString]) -> Result<ExitCode> {
        let current_dir = std::env::current_dir().context("Failed to read the current directory")?;
        let location = match find_config_argument(argv) {
            Some(path) => Some(TaskFileLocation::from_path(&path, &current_dir)?),
            None => find_task_file(&current_dir),
        };
        let task_file = location
            .as_ref()
            .map(|location| TaskFile::load(&location.path))
            .transpose()?;

        if let (Some(location), Some(task_file)) = (&location, &task_file)
            && self.delegate
            && !task_file.settings.runner.is_empty()
            && std::env::var_os(DELEGATED_ENV).is_none()
            && !skips_delegation(argv)
        {
            return delegate(&task_file.settings.runner, argv, location);
        }

        let project = preset::apply_presets(location, task_file, &current_dir);
        let parsed = match parse_args(
            argv.iter().cloned(),
            project.as_ref().map(|project| &project.task_file),
            project.as_ref().and_then(|project| project.location.as_ref()),
        ) {
            Ok(parsed) => parsed,
            Err(error) => {
                if error.kind() == clap::error::ErrorKind::DisplayHelp
                    && let Some(project) = &project
                    && let Some(names) = help::requested_names(argv, &project.task_file, project.location.as_ref())
                {
                    print_named_help(&project.task_file, &names)?;
                    return Ok(ExitCode::SUCCESS);
                }
                let _ = error.print();
                return Ok(if error.use_stderr() {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                });
            }
        };

        if let Some(XtaskCommand::Completion(completion)) = parsed.args.command {
            generate_completion(
                completion.shell,
                completion.install,
                parsed.args.verbose,
                project.as_ref().map(|project| &project.task_file),
                project.as_ref().and_then(|project| project.location.as_ref()),
            )?;
            return Ok(ExitCode::SUCCESS);
        }

        if let Some(XtaskCommand::Clean(clean_args)) = parsed.args.command {
            return run_clean_subcommand(
                clean_args,
                parsed.args.dryrun,
                parsed.args.verbose,
                parsed.args.output,
                parsed.args.color,
                project.as_ref(),
                &current_dir,
            );
        }

        let Some(project) = project else {
            anyhow::bail!(
                "No {TASK_FILE_NAME} or Cargo project found in {} or its parents up to the git repository root",
                path_to_slash_string(&current_dir)
            );
        };

        let builtins = self.builtins_with_presets(&project);
        project.task_file.validate(&builtins.keys().cloned().collect())?;
        let user_config = UserConfig::load()?;
        let options = parsed.into_options(&project.task_file, &user_config, runner::current_os())?;

        let mut variables = BTreeMap::new();
        for (name, provider) in &self.variables {
            let values = provider(&project.root).with_context(|| format!("Failed to compute variable {name}"))?;
            variables.insert(name.clone(), values);
        }

        let success = runner::run(&project.task_file, &project.root, &options, &builtins, variables)?;
        Ok(if success { ExitCode::SUCCESS } else { ExitCode::FAILURE })
    }

    /// IDs of the tasks a run with the given arguments would execute, in task file order, without running them.
    ///
    /// Useful in a project's own tests to check which tasks its flags enable.
    /// Variable providers are not evaluated.
    ///
    /// # Errors
    ///
    /// Returns an error if the task file is missing or invalid, the arguments do not parse,
    /// or the tasks cannot be resolved.
    pub fn resolve_task_ids(&self, argv: &[OsString]) -> Result<Vec<String>> {
        let current_dir = std::env::current_dir().context("Failed to read the current directory")?;
        let location = match find_config_argument(argv) {
            Some(path) => Some(TaskFileLocation::from_path(&path, &current_dir)?),
            None => find_task_file(&current_dir),
        };
        let task_file = location
            .as_ref()
            .map(|location| TaskFile::load(&location.path))
            .transpose()?;
        let project = preset::apply_presets(location, task_file, &current_dir).with_context(|| {
            format!(
                "No {TASK_FILE_NAME} or Cargo project found in {}",
                path_to_slash_string(&current_dir)
            )
        })?;
        let builtins = self.builtins_with_presets(&project);
        project.task_file.validate(&builtins.keys().cloned().collect())?;
        let parsed = parse_args(
            argv.iter().cloned(),
            Some(&project.task_file),
            project.location.as_ref(),
        )?;
        let options = parsed.into_options(&project.task_file, &UserConfig::default(), runner::current_os())?;
        let tasks = runner::plan(&project.task_file, &project.root, &options, &builtins, false)?;
        Ok(tasks.into_iter().map(|task| task.id).collect())
    }

    /// The registered builtins together with the preset builtins, where a registered builtin replaces a preset one.
    fn builtins_with_presets(&self, project: &ProjectTasks) -> BTreeMap<String, Arc<dyn Builtin>> {
        let mut builtins = project.builtins.clone();
        builtins.extend(
            self.builtins
                .iter()
                .map(|(name, builtin)| (name.clone(), Arc::clone(builtin))),
        );
        builtins
    }
}

/// Execute the `xtask clean` subcommand inside or outside a project.
fn run_clean_subcommand(
    clean_args: CleanArgs,
    dry_run: bool,
    verbose: bool,
    output_override: Option<OutputMode>,
    color_override: Option<ColorMode>,
    project: Option<&ProjectTasks>,
    current_dir: &Path,
) -> Result<ExitCode> {
    let user_config = UserConfig::load()?;
    let env = EnvSnapshot::from_process();
    let output_mode = output_override.or(user_config.output).unwrap_or_default().resolve(&env);
    let color_mode = color_override.or(user_config.color).unwrap_or_default();
    let colors_enabled = color_mode.resolve(output_mode, &env);
    let palette = StylePalette::new(colors_enabled);

    let overrides = clean_args.into_overrides(dry_run, verbose);
    let repo_config = project.map(|project| &project.task_file.clean);
    let project_root = project.map(|project| project.root.as_path());
    let options = clean::CleanOptions::resolve(
        &overrides,
        repo_config,
        &user_config.clean,
        project_root,
        runner::current_os(),
        false,
    )?;

    let show_progress = !options.quiet && output_mode == ResolvedOutputMode::Rich;
    let progress = clean::CleanProgressBar::new(show_progress, colors_enabled);
    progress.start_discovery();
    let discovery = clean::discover_targets(&options, current_dir)?;
    let report = clean::scan_targets_with_progress(
        discovery.targets,
        discovery.skipped,
        &options,
        SystemTime::now(),
        &progress,
    );
    progress.finish();
    let display_root = project_root.or(Some(current_dir));

    {
        let mut stdout = io::stdout().lock();
        clean::write_scan_report(&mut stdout, &report, &options, &palette, display_root)?;
    }

    if options.dry_run || report.entries.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }

    let summary = clean::execute_clean_with_progress(&report, &options, &progress)?;
    progress.finish();
    {
        let mut stdout = io::stdout().lock();
        clean::write_execution_summary(&mut stdout, &summary, &palette)?;
    }

    Ok(if summary.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Print or install the shell completion script, including the project flags when a task file was found.
fn generate_completion(
    shell: Shell,
    install: bool,
    verbose: bool,
    task_file: Option<&TaskFile>,
    location: Option<&TaskFileLocation>,
) -> Result<()> {
    let command = cli::build_command(task_file, location);
    cli_tools_common::generate_shell_completion(shell, command, install, verbose, "xtask")
}

/// Print the help of the named task groups and tasks, separated by blank lines.
fn print_named_help(task_file: &TaskFile, names: &[String]) -> Result<()> {
    for (index, mut command) in help::help_commands(task_file, names)?.into_iter().enumerate() {
        if index > 0 {
            println!();
        }
        command.print_help().context("Failed to print the help")?;
    }
    Ok(())
}

/// Return whether `argv` asks for a local meta-operation (`--help`, `-h`, `--version`, `-V`, or `completion`)
/// that must never execute an untrusted `[settings].runner` command from `xtask.toml`.
fn skips_delegation(argv: &[OsString]) -> bool {
    let mut skip_next = false;
    for arg in argv.iter().skip(1) {
        if skip_next {
            skip_next = false;
            continue;
        }
        let Some(text) = arg.to_str() else {
            continue;
        };
        if text == "--" {
            return false;
        }
        if matches!(
            text,
            "-C" | "--config"
                | "-S"
                | "--scope"
                | "-j"
                | "--jobs"
                | "-O"
                | "--output"
                | "-K"
                | "--color"
                | "-T"
                | "--tail-lines"
        ) {
            skip_next = true;
            continue;
        }
        if matches!(text, "-h" | "--help" | "-V" | "--version" | "clean" | "completion") {
            return true;
        }
        if let Some(short_group) = text.strip_prefix('-').filter(|rest| !rest.starts_with('-')) {
            for character in short_group.chars() {
                if matches!(character, 'C' | 'S' | 'j' | 'O' | 'K' | 'T') {
                    // The rest of this short flag group is the option's value.
                    break;
                }
                if matches!(character, 'h' | 'V') {
                    return true;
                }
            }
        }
    }
    false
}

/// Run the project runner from `[settings]` with the same arguments and return its exit code.
fn delegate(runner: &[String], argv: &[OsString], location: &TaskFileLocation) -> Result<ExitCode> {
    let Some((program, runner_args)) = runner.split_first() else {
        anyhow::bail!("The runner setting is empty");
    };
    let program_path = Path::new(program);
    let resolved_program = if program_path.is_relative() && program_path.components().count() > 1 {
        location.root.join(program_path)
    } else {
        process::resolve_program(program)
    };
    let status = std::process::Command::new(&resolved_program)
        .args(runner_args)
        .args(argv.iter().skip(1))
        .current_dir(std::env::current_dir().unwrap_or_else(|_| location.root.clone()))
        .env(DELEGATED_ENV, "1")
        .status()
        .with_context(|| format!("Failed to start the project runner '{}'", runner.join(" ")))?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

#[cfg(all(test, unix))]
mod test_runner_api {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    const TASK_FILE: &str = r#"
        [[tasks]]
        id = "prepare"
        label = "Prepare"
        builtin = "prepare-device"

        [[tasks]]
        id = "check"
        label = "Check"
        deps = ["prepare"]
        command = ["sh", "-c", "test \"$0 $1\" = \"dev-1 a.js\" && test \"$2\" = b.js", "${DEVICE}", "${TARGETS}"]
    "#;

    static BUILTIN_RAN: AtomicBool = AtomicBool::new(false);

    #[expect(clippy::unnecessary_wraps, reason = "matches the Builtin signature")]
    fn prepare_device(context: &TaskContext, _log_path: &Path) -> Result<TaskActionResult> {
        BUILTIN_RAN.store(true, Ordering::SeqCst);
        context.set_variable("DEVICE", vec!["dev-1".to_owned()]);
        Ok(if context.dry_run {
            TaskActionResult::DryRun
        } else {
            TaskActionResult::Passed
        })
    }

    #[test]
    fn runs_registered_builtins_and_variable_providers() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let task_file = temp.path().join("xtask.toml");
        std::fs::write(&task_file, TASK_FILE).expect("should write task file");

        let runner = Runner::new()
            .builtin("prepare-device", prepare_device)
            .variable("TARGETS", |_root| Ok(vec!["a.js".to_owned(), "b.js".to_owned()]));
        let argv: Vec<OsString> = ["xtask", "-O", "plain", "-K", "never", "-C"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(task_file.into_os_string()))
            .collect();
        let code = runner.run_with_args(&argv).expect("run should start");
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(BUILTIN_RAN.load(Ordering::SeqCst));

        let ids = runner.resolve_task_ids(&argv).expect("tasks should resolve");
        assert_eq!(ids, ["prepare", "check"]);
    }
}

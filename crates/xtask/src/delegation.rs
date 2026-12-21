//! Handing a run over to the project runner named by `runner` in the task file's `[settings]`.
//!
//! Help, version, completion, clean, and task listing stay in the generic binary.
//! None of them runs a builtin, and a `cargo run` runner may have to compile before it prints anything.
//! A `cargo run` runner is built first with machine readable cargo output,
//! so a spinner names the crates being compiled instead of leaving the terminal silent.

use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cli_tools_common::colors_enabled_for_stderr;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Deserialize;

use crate::DELEGATED_ENV;
use crate::builtin::Builtin;
use crate::config::TaskFileLocation;
use crate::process;
use crate::scheduler::{TaskActionResult, TaskContext};

/// How long a runner build may take before the spinner appears, so an up to date runner starts without output.
const SPINNER_DELAY: Duration = Duration::from_millis(300);

/// How often the spinner redraws while cargo builds the runner.
const SPINNER_TICK: Duration = Duration::from_millis(100);

/// Generic options whose value is the next argument.
const VALUE_OPTIONS: &[&str] = &[
    "-C",
    "--config",
    "-S",
    "--scope",
    "-j",
    "--jobs",
    "-O",
    "--output",
    "-K",
    "--color",
    "-T",
    "--tail-lines",
];

/// Short generic options whose value is the rest of a short flag group or the next argument.
const SHORT_VALUE_OPTIONS: &[char] = &['C', 'S', 'j', 'O', 'K', 'T'];

/// Stand-in for a builtin that only the project runner provides.
///
/// The generic binary registers it for listing the tasks of a project that sets `runner`,
/// so the task file validates without starting the runner.
pub struct RunnerBuiltin;

/// The parts of one `cargo build --message-format=json-*` message that the runner build progress uses.
#[derive(Debug, Deserialize)]
struct CargoMessage {
    /// Message kind, such as `compiler-artifact` or `compiler-message`.
    reason: String,
    /// Whether an artifact was already up to date.
    #[serde(default)]
    fresh: bool,
    /// The target an artifact belongs to.
    target: Option<CargoMessageTarget>,
    /// The diagnostic of a `compiler-message`.
    message: Option<CargoDiagnostic>,
}

/// The target of a cargo artifact message.
#[derive(Debug, Deserialize)]
struct CargoMessageTarget {
    /// Crate target name.
    name: String,
}

/// The diagnostic of a cargo compiler message.
#[derive(Debug, Deserialize)]
struct CargoDiagnostic {
    /// The diagnostic as rustc prints it.
    rendered: Option<String>,
}

/// What the runner build reports to the progress loop.
#[derive(Debug, PartialEq, Eq)]
enum BuildEvent {
    Compiled(String),
    Diagnostic(String),
}

impl Builtin for RunnerBuiltin {
    fn run(&self, _context: &TaskContext, _log_path: &Path) -> Result<TaskActionResult> {
        bail!("This builtin is provided by the project runner set in [settings]")
    }
}

impl CargoMessage {
    /// The progress event of this message, if it has one.
    fn into_event(self) -> Option<BuildEvent> {
        match self.reason.as_str() {
            "compiler-artifact" if !self.fresh => self.target.map(|target| BuildEvent::Compiled(target.name)),
            "compiler-message" => self
                .message
                .and_then(|message| message.rendered)
                .map(BuildEvent::Diagnostic),
            _ => None,
        }
    }
}

/// Return whether `argv` asks for an operation that the generic binary handles itself.
///
/// `--help`, `-h`, `--version`, `-V`, `clean`, and `completion` must never
/// execute an untrusted `[settings].runner` command from `xtask.toml`.
/// `list` only reads the task file, so it skips the runner and the build that a `cargo run` runner may need.
pub fn runs_locally(argv: &[OsString]) -> bool {
    let mut skip_next = false;
    let mut seen_positional = false;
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
        if VALUE_OPTIONS.contains(&text) {
            skip_next = true;
            continue;
        }
        if matches!(text, "-h" | "--help" | "-V" | "--version" | "clean" | "completion") {
            return true;
        }
        if let Some(short_group) = text.strip_prefix('-').filter(|rest| !rest.starts_with('-')) {
            for character in short_group.chars() {
                if SHORT_VALUE_OPTIONS.contains(&character) {
                    // The rest of this short flag group is the option's value.
                    break;
                }
                if matches!(character, 'h' | 'V') {
                    return true;
                }
            }
        } else if !text.starts_with('-') {
            if !seen_positional && text == "list" {
                return true;
            }
            seen_positional = true;
        }
    }
    false
}

/// Run the project runner from `[settings]` with the same arguments and return its exit code.
///
/// A `cargo run` runner is built first with a progress spinner,
/// and a failed build returns cargo's exit code without starting the run.
///
/// # Errors
///
/// Returns an error if the runner setting is empty, or the runner or its build cannot be started.
pub fn delegate(runner: &[String], argv: &[OsString], location: &TaskFileLocation) -> Result<ExitCode> {
    let Some((program, runner_args)) = runner.split_first() else {
        bail!("The runner setting is empty");
    };
    let program_path = Path::new(program);
    let resolved_program = if program_path.is_relative() && program_path.components().count() > 1 {
        location.root.join(program_path)
    } else {
        process::resolve_program(program)
    };
    let current_dir = std::env::current_dir().unwrap_or_else(|_| location.root.clone());

    if let Some(build_args) = cargo_build_args(program, runner_args, colors_enabled_for_stderr()) {
        let status = build_runner(&resolved_program, &build_args, &current_dir)?;
        if !status.success() {
            return Ok(exit_code(status));
        }
    }

    let status = Command::new(&resolved_program)
        .args(runner_args)
        .args(argv.iter().skip(1))
        .current_dir(&current_dir)
        .env(DELEGATED_ENV, "1")
        .status()
        .with_context(|| format!("Failed to start the project runner '{}'", runner.join(" ")))?;
    Ok(exit_code(status))
}

/// The `cargo build` arguments that compile a `cargo run` runner, or `None` for any other runner.
///
/// The cargo options before and after `run` carry over,
/// and the runner's own arguments after `--` are left out.
/// A runner that picks its own `--message-format` is not built ahead.
fn cargo_build_args(program: &str, runner_args: &[String], colors: bool) -> Option<Vec<String>> {
    let is_cargo = Path::new(program)
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo"));
    if !is_cargo {
        return None;
    }
    let cargo_args: Vec<&String> = runner_args.iter().take_while(|arg| *arg != "--").collect();
    let run_index = cargo_args.iter().position(|arg| *arg == "run")?;
    if cargo_args.iter().any(|arg| arg.starts_with("--message-format")) {
        return None;
    }
    let mut build_args: Vec<String> = cargo_args.iter().take(run_index).map(|arg| (*arg).clone()).collect();
    build_args.push("build".to_owned());
    build_args.extend(cargo_args.iter().skip(run_index + 1).map(|arg| (*arg).clone()));
    if !cargo_args.iter().any(|arg| *arg == "-q" || *arg == "--quiet") {
        build_args.push("--quiet".to_owned());
    }
    let message_format = if colors {
        "--message-format=json-diagnostic-rendered-ansi"
    } else {
        "--message-format=json"
    };
    build_args.push(message_format.to_owned());
    Some(build_args)
}

/// Build a `cargo run` runner, showing a spinner with the compiled crates once the build takes a moment.
fn build_runner(program: &Path, build_args: &[String], current_dir: &Path) -> Result<ExitStatus> {
    let mut child = Command::new(program)
        .args(build_args)
        .current_dir(current_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to build the project runner with '{}'", program.display()))?;
    let stdout = child.stdout.take().context("Failed to read the runner build output")?;

    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let Some(event) = parse_build_event(&line) else {
                continue;
            };
            if sender.send(event).is_err() {
                break;
            }
        }
    });

    let started = Instant::now();
    let mut spinner: Option<ProgressBar> = None;
    let mut compiled_count = 0_usize;
    let mut last_crate = String::new();
    loop {
        match receiver.recv_timeout(SPINNER_TICK) {
            Ok(BuildEvent::Compiled(name)) => {
                compiled_count += 1;
                last_crate = name;
            }
            Ok(BuildEvent::Diagnostic(rendered)) => match &spinner {
                Some(spinner) => spinner.suspend(|| eprint!("{rendered}")),
                None => eprint!("{rendered}"),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if spinner.is_none() && started.elapsed() >= SPINNER_DELAY {
            spinner = Some(runner_build_spinner());
        }
        if let Some(spinner) = &spinner {
            spinner.set_message(build_message(compiled_count, &last_crate));
        }
    }
    if let Some(spinner) = spinner {
        spinner.finish_and_clear();
    }
    let _ = reader.join();
    child.wait().context("Failed to wait for the runner build")
}

/// Parse one line of cargo's JSON output into a progress event.
fn parse_build_event(line: &str) -> Option<BuildEvent> {
    serde_json::from_str::<CargoMessage>(line).ok()?.into_event()
}

/// The spinner text for the runner build so far.
fn build_message(compiled_count: usize, last_crate: &str) -> String {
    if compiled_count == 0 {
        "Building the project runner".to_owned()
    } else {
        format!("Building the project runner, compiled {compiled_count}: {last_crate}")
    }
}

/// A stderr spinner for the runner build, hidden when stderr is not a terminal.
fn runner_build_spinner() -> ProgressBar {
    let progress_bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    let style = ProgressStyle::with_template("{spinner} {msg} ({elapsed})")
        .unwrap_or_else(|_| ProgressStyle::default_spinner());
    progress_bar.set_style(style);
    progress_bar.enable_steady_tick(SPINNER_TICK);
    progress_bar
}

/// Convert a child process status into this process's exit code.
fn exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from)
}

#[cfg(test)]
mod test_runs_locally {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        std::iter::once("xtask")
            .chain(values.iter().copied())
            .map(OsString::from)
            .collect()
    }

    #[test]
    fn help_version_and_meta_subcommands_run_locally() {
        for values in [
            &["-h"][..],
            &["--help"],
            &["-ah"],
            &["--version"],
            &["clean"],
            &["completion", "zsh"],
            &["cargo-fmt", "-h"],
        ] {
            assert!(runs_locally(&args(values)), "{values:?}");
        }
    }

    #[test]
    fn list_runs_locally_only_as_the_subcommand() {
        assert!(runs_locally(&args(&["list"])));
        assert!(runs_locally(&args(&["list", "test", "--verbose"])));
        assert!(runs_locally(&args(&["-a", "-O", "plain", "list"])));
        assert!(runs_locally(&args(&["-Oplain", "list"])));
        assert!(!runs_locally(&args(&["test", "list"])));
        assert!(!runs_locally(&args(&["-C", "list"])));
        assert!(!runs_locally(&args(&["--", "list"])));
    }

    #[test]
    fn task_runs_are_handed_over() {
        assert!(!runs_locally(&args(&[])));
        assert!(!runs_locally(&args(&["-a", "fmt"])));
        assert!(!runs_locally(&args(&["--dryrun", "test"])));
        assert!(!runs_locally(&args(&["-Ch", "fmt"])));
    }
}

#[cfg(test)]
mod test_cargo_build_args {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn turns_cargo_run_into_a_quiet_json_build() {
        let build = cargo_build_args(
            "cargo",
            &strings(&["run", "--quiet", "--package", "xtask", "--"]),
            false,
        );
        assert_eq!(
            build,
            Some(strings(&[
                "build",
                "--quiet",
                "--package",
                "xtask",
                "--message-format=json"
            ]))
        );
    }

    #[test]
    fn keeps_toolchain_and_release_options_and_drops_runner_arguments() {
        let build = cargo_build_args(
            "C:/Users/me/.cargo/bin/cargo.exe",
            &strings(&["+nightly", "run", "--release", "-p", "xtask", "--", "--extra"]),
            true,
        );
        assert_eq!(
            build,
            Some(strings(&[
                "+nightly",
                "build",
                "--release",
                "-p",
                "xtask",
                "--quiet",
                "--message-format=json-diagnostic-rendered-ansi",
            ]))
        );
    }

    #[test]
    fn keeps_a_short_quiet_flag() {
        let build = cargo_build_args("cargo", &strings(&["run", "-q", "--bin", "runner"]), false);
        assert_eq!(
            build,
            Some(strings(&["build", "-q", "--bin", "runner", "--message-format=json"]))
        );
    }

    #[test]
    fn other_runners_are_not_built_ahead() {
        assert_eq!(
            cargo_build_args("./target/release/runner", &strings(&["run"]), false),
            None
        );
        assert_eq!(cargo_build_args("cargo", &strings(&["xtask"]), false), None);
        assert_eq!(
            cargo_build_args("cargo", &strings(&["xtask", "--", "run"]), false),
            None
        );
        assert_eq!(
            cargo_build_args(
                "cargo",
                &strings(&["run", "--message-format=short", "-p", "xtask"]),
                false
            ),
            None
        );
    }
}

#[cfg(test)]
mod test_build_events {
    use super::*;

    #[test]
    fn reports_compiled_crates_but_not_fresh_ones() {
        let compiled = r#"{"reason":"compiler-artifact","target":{"name":"serde","kind":["lib"]},"fresh":false}"#;
        let fresh = r#"{"reason":"compiler-artifact","target":{"name":"anyhow","kind":["lib"]},"fresh":true}"#;
        assert_eq!(
            parse_build_event(compiled),
            Some(BuildEvent::Compiled("serde".to_owned()))
        );
        assert_eq!(parse_build_event(fresh), None);
    }

    #[test]
    fn reports_rendered_diagnostics() {
        let message = r#"{"reason":"compiler-message","message":{"rendered":"warning: unused\n","level":"warning"}}"#;
        assert_eq!(
            parse_build_event(message),
            Some(BuildEvent::Diagnostic("warning: unused\n".to_owned()))
        );
    }

    #[test]
    fn ignores_other_messages_and_plain_text() {
        assert_eq!(parse_build_event(r#"{"reason":"build-finished","success":true}"#), None);
        assert_eq!(parse_build_event("not json"), None);
    }

    #[test]
    fn message_counts_compiled_crates() {
        assert_eq!(build_message(0, ""), "Building the project runner");
        assert_eq!(
            build_message(3, "serde"),
            "Building the project runner, compiled 3: serde"
        );
    }
}

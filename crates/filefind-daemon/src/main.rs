//! Filefind daemon - background file indexing service.
//!
//! This daemon monitors file systems and keeps the file index up to date.

mod commands;
mod daemon;
mod ipc_server;
mod mft;
mod path_cache;
mod pruner;
mod scanner;
#[cfg(test)]
mod test_fixtures;
mod usn;
mod usn_buffer;
mod watcher;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
#[cfg(windows)]
use windows::Win32::System::Console::FreeConsole;

use cli_tools_common::{format_number, print_cyan, print_green};
use filefind_common::{Config, IpcClient, LogLevel, get_log_directory};

/// Background file indexing daemon for filefind
#[derive(Parser)]
#[command(about, author, version = cli_tools_version::VERSION_INFO, name = env!("CARGO_BIN_NAME"))]
struct DaemonCli {
    /// Subcommand to execute
    #[command(subcommand)]
    command: Option<Command>,

    /// Set the log level
    #[arg(short = 'l', long = "log", value_enum, global = true)]
    log_level: Option<LogLevel>,

    /// Print verbose output
    #[arg(short, long, global = true)]
    verbose: bool,
}

/// Subcommands for `filefindd`.
#[derive(Debug, Subcommand)]
enum Command {
    /// Start the daemon and begin indexing
    Start {
        /// Run in foreground instead of daemonizing
        #[arg(short, long)]
        foreground: bool,

        /// Hide the console window (for use with Task Scheduler)
        #[arg(short = 'H', long)]
        hidden: bool,

        /// Force a full rescan of all volumes
        #[arg(short, long)]
        rescan: bool,

        /// Host the embedded local web dashboard in-process
        #[arg(short = 'w', long)]
        web: bool,
    },

    /// Stop the running daemon
    Stop,

    /// Check daemon status
    Status,

    /// Perform a one-time scan without starting the daemon
    Scan {
        /// Specific path to scan (defaults to all configured drives)
        #[arg(value_hint = clap::ValueHint::DirPath)]
        path: Option<PathBuf>,

        /// Force a clean scan (delete existing entries before inserting new ones)
        #[arg(short, long)]
        force: bool,
    },

    /// Show index statistics
    Stats,

    /// List indexed volumes
    Volumes {
        /// Show detailed information
        #[arg(short, long)]
        detailed: bool,
    },

    /// Detect available drives and their types
    Detect,

    /// Delete the database and start fresh
    Reset {
        /// Skip confirmation prompt
        #[arg(short, long)]
        force: bool,
    },

    /// Remove database entries for files/directories that no longer exist
    Prune,

    /// Migrate a legacy SQLite index into filefind.redb without scanning or starting the daemon
    Migrate,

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

/// Parse arguments and dispatch the requested `filefindd` command.
fn main() -> Result<()> {
    let args = DaemonCli::parse();

    if let Some(Command::Completion { shell, install }) = &args.command {
        return cli_tools_common::generate_shell_completion(
            *shell,
            DaemonCli::command(),
            *install,
            args.verbose,
            env!("CARGO_BIN_NAME"),
        );
    }

    // Hide the console window if requested (must happen before any output)
    #[cfg(windows)]
    if matches!(args.command, Some(Command::Start { hidden: true, .. })) {
        hide_console_window();
    }

    // Determine whether this invocation should log to a rolling file rather than console.
    let use_file_logging = matches!(args.command, Some(Command::Start { foreground: false, .. }))
        || (matches!(args.command, Some(Command::Start { foreground: true, .. })) && !std::io::stdout().is_terminal());

    // Extract force flag from Scan command if present
    let force_clean_scan = match &args.command {
        Some(Command::Scan { force, .. }) => Some(*force),
        _ => None,
    };

    // Load config strictly so malformed TOML reports an actionable error instead of silently using defaults.
    let mut config = Config::load_strict()?;
    apply_cli_args(&mut config, args.log_level, args.verbose, force_clean_scan);

    // Initialize logging based on mode
    init_logging(config.daemon.log_level, use_file_logging)?;

    tracing::debug!("Loaded configuration");
    tracing::trace!("{config:#?}");

    match args.command {
        Some(Command::Start {
            foreground,
            rescan,
            web,
            ..
        }) => {
            let options = daemon::DaemonOptions {
                foreground,
                rescan,
                web,
                ..Default::default()
            };
            commands::start_daemon(&options, &config)
        }
        Some(Command::Stop) => {
            commands::stop_daemon();
            Ok(())
        }
        Some(Command::Status) => commands::show_status(&config),
        Some(Command::Scan { path, .. }) => tokio::runtime::Runtime::new()?.block_on(scanner::run_scan(path, &config)),
        Some(Command::Stats) => commands::show_stats(&config),
        Some(Command::Volumes { detailed }) => commands::list_volumes(&config.database_path(), detailed),
        Some(Command::Detect) => {
            commands::detect_drives(&config);
            Ok(())
        }
        Some(Command::Reset { force }) => reset_database(&config.database_path(), force),
        Some(Command::Prune) => run_prune(&config),
        Some(Command::Migrate) => commands::migrate_database(&config),
        Some(Command::Completion { .. }) => unreachable!("Handled above"),
        None => {
            // Default: show status.
            commands::show_status(&config)
        }
    }
}

/// Initialize logging based on log level and whether the daemon is running detached.
///
/// Interactive commands and piped status/query commands log to stdout without creating log files.
/// Detached daemon processes log to rolling daily files in `~/logs/filefind/`.
fn init_logging(log_level: LogLevel, use_file_logging: bool) -> Result<()> {
    let filter = EnvFilter::new(log_level.as_filter_str());

    if use_file_logging {
        // Background or detached mode: log to file
        let log_dir = get_log_directory()?;
        std::fs::create_dir_all(&log_dir).context("Failed to create log directory")?;

        // Create a rolling file appender (daily rotation)
        // Use builder to get proper filename format: filefindd.2024-01-15.log
        let file_appender = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("filefindd")
            .filename_suffix("log")
            .build(&log_dir)
            .context("Failed to create log file appender")?;

        tracing_subscriber::registry()
            .with(filter)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(file_appender)
                    .with_ansi(false),
            )
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    Ok(())
}

/// Apply CLI arguments to the config, with CLI args taking precedence.
const fn apply_cli_args(
    config: &mut Config,
    log_level: Option<LogLevel>,
    verbose: bool,
    force_clean_scan: Option<bool>,
) {
    if let Some(level) = log_level {
        config.daemon.log_level = level;
    }
    if verbose {
        config.daemon.verbose = true;
        // Only upgrade log level if current level is less verbose than Debug
        if matches!(
            config.daemon.log_level,
            LogLevel::Error | LogLevel::Warn | LogLevel::Info
        ) {
            config.daemon.log_level = LogLevel::Debug;
        }
    }
    if let Some(force) = force_clean_scan
        && force
    {
        config.daemon.force_clean_scan = true;
    }
}

/// Delete the database file and its SQLite sidecars to start fresh, refusing while the daemon is running.
fn reset_database(database_path: &Path, force: bool) -> Result<()> {
    let daemon_running = IpcClient::new().is_daemon_running();
    reset_database_with_running_check(database_path, force, daemon_running)
}

/// Reset the database to start fresh, refusing while the daemon is running
/// or when `database_path` points directly to a legacy `SQLite` backup.
fn reset_database_with_running_check(database_path: &Path, force: bool, daemon_running: bool) -> Result<()> {
    if daemon_running {
        anyhow::bail!("Cannot reset the database while filefindd is running. Stop it first with 'filefindd stop'.");
    }

    if !force {
        let sidecars = sqlite_sidecar_paths(database_path);
        let pending_legacy = filefind_common::Database::pending_migration(database_path).unwrap_or(None);
        if !database_path.exists() && !sidecars.iter().any(|path| path.exists()) && pending_legacy.is_none() {
            tracing::debug!("Database does not exist at: {}", database_path.display());
            return Ok(());
        }

        println!("This will reset the database at: {}", database_path.display());
        print!("Are you sure? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout())?;

        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;

        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Aborted");
            return Ok(());
        }
    }

    match filefind_common::Database::reset_at(database_path)? {
        filefind_common::ResetOutcome::NotFound => {
            tracing::debug!("Database does not exist at: {}", database_path.display());
        }
        filefind_common::ResetOutcome::Deleted { path } => {
            println!("Database deleted: {}", path.display());
        }
        filefind_common::ResetOutcome::ResetEmpty { path, legacy_preserved } => {
            let preserved = legacy_preserved
                .iter()
                .map(|legacy| legacy.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "Database reset to empty at {} (legacy SQLite backup preserved at {preserved})",
                path.display()
            );
        }
    }

    Ok(())
}

/// Return the SQLite `-wal` and `-shm` sidecar paths associated with `database_path`.
fn sqlite_sidecar_paths(database_path: &Path) -> [PathBuf; 2] {
    let mut wal_path = database_path.as_os_str().to_os_string();
    wal_path.push("-wal");
    let mut shm_path = database_path.as_os_str().to_os_string();
    shm_path.push("-shm");
    [PathBuf::from(wal_path), PathBuf::from(shm_path)]
}

/// Prune database entries for files/directories that no longer exist.
fn run_prune(config: &Config) -> Result<()> {
    let database_path = config.database_path();
    if let Some(pending) = filefind_common::Database::pending_migration(&database_path)? {
        anyhow::bail!("{}", pending.format_message("filefind", "filefindd migrate"));
    }

    let resolved = filefind_common::Database::resolve_paths(&database_path)?;
    if !resolved.destination.exists() {
        print_cyan!("Database does not exist at: {}", resolved.destination.display());
        return Ok(());
    }

    let database = filefind_common::Database::open(&resolved.destination)?;

    print_cyan!("Pruning database entries for missing files and directories...");

    let stats = pruner::prune_missing_entries(&database, config.daemon.verbose)?;

    print_green!(
        "Prune complete: removed {} files and {} directories ({} entries checked, {} checks skipped)",
        format_number(stats.files_removed),
        format_number(stats.directories_removed),
        format_number(stats.entries_checked),
        format_number(stats.checks_skipped)
    );

    Ok(())
}

/// Detach from the console window so the process runs silently in the background.
///
/// This is intended for use with Task Scheduler or other launchers that would
/// otherwise spawn a visible terminal window.
/// Calling `FreeConsole` releases the process's association with its console,
/// which causes Windows to close the console window.
#[cfg(windows)]
#[expect(unsafe_code, reason = "hiding the console window through the Win32 API")]
fn hide_console_window() {
    unsafe {
        // FreeConsole returns an error if the process is not attached to a console, which is harmless.
        // Just ignore it.
        let _ = FreeConsole();
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    /// Helper to parse daemon CLI args from a string slice.
    fn parse(args: &[&str]) -> DaemonCli {
        let mut full_args = vec!["filefindd"];
        full_args.extend_from_slice(args);
        DaemonCli::try_parse_from(full_args).expect("Failed to parse args")
    }

    /// Helper that expects parsing to fail.
    fn parse_err(args: &[&str]) {
        let mut full_args = vec!["filefindd"];
        full_args.extend_from_slice(args);
        assert!(
            DaemonCli::try_parse_from(full_args).is_err(),
            "Expected parse to fail for args: {args:?}"
        );
    }

    // ── No arguments ──────────────────────────────────────────────

    #[test]
    fn test_no_args_defaults() {
        let cli = parse(&[]);
        assert!(cli.command.is_none());
        assert!(cli.log_level.is_none());
        assert!(!cli.verbose);
    }

    // ── Start subcommand ──────────────────────────────────────────

    #[test]
    fn test_start_defaults() {
        let cli = parse(&["start"]);
        match cli.command {
            Some(Command::Start {
                foreground,
                hidden,
                rescan,
                web,
            }) => {
                assert!(!foreground);
                assert!(!hidden);
                assert!(!rescan);
                assert!(!web);
            }
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_web_flag() {
        let cli = parse(&["start", "-w"]);
        match cli.command {
            Some(Command::Start { web, .. }) => assert!(web),
            other => panic!("Expected Start command, got {other:?}"),
        }

        let cli_long = parse(&["start", "--web"]);
        match cli_long.command {
            Some(Command::Start { web, .. }) => assert!(web),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_foreground() {
        let cli = parse(&["start", "--foreground"]);
        match cli.command {
            Some(Command::Start { foreground, .. }) => assert!(foreground),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_foreground_short() {
        let cli = parse(&["start", "-f"]);
        match cli.command {
            Some(Command::Start { foreground, .. }) => assert!(foreground),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_hidden() {
        let cli = parse(&["start", "--hidden"]);
        match cli.command {
            Some(Command::Start { hidden, .. }) => assert!(hidden),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_hidden_short() {
        let cli = parse(&["start", "-H"]);
        match cli.command {
            Some(Command::Start { hidden, .. }) => assert!(hidden),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_foreground_and_hidden() {
        let cli = parse(&["start", "-f", "-H"]);
        match cli.command {
            Some(Command::Start { foreground, hidden, .. }) => {
                assert!(foreground);
                assert!(hidden);
            }
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_rescan() {
        let cli = parse(&["start", "--rescan"]);
        match cli.command {
            Some(Command::Start { rescan, .. }) => assert!(rescan),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_rescan_short() {
        let cli = parse(&["start", "-r"]);
        match cli.command {
            Some(Command::Start { rescan, .. }) => assert!(rescan),
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    #[test]
    fn test_start_foreground_and_rescan() {
        let cli = parse(&["start", "-f", "-r"]);
        match cli.command {
            Some(Command::Start { foreground, rescan, .. }) => {
                assert!(foreground);
                assert!(rescan);
            }
            other => panic!("Expected Start command, got {other:?}"),
        }
    }

    // ── Stop subcommand ───────────────────────────────────────────

    #[test]
    fn test_stop() {
        let cli = parse(&["stop"]);
        assert!(matches!(cli.command, Some(Command::Stop)));
    }

    // ── Status subcommand ─────────────────────────────────────────

    #[test]
    fn test_status() {
        let cli = parse(&["status"]);
        assert!(matches!(cli.command, Some(Command::Status)));
    }

    // ── Scan subcommand ───────────────────────────────────────────

    #[test]
    fn test_scan_defaults() {
        let cli = parse(&["scan"]);
        match cli.command {
            Some(Command::Scan { path, force }) => {
                assert!(path.is_none());
                assert!(!force);
            }
            other => panic!("Expected Scan command, got {other:?}"),
        }
    }

    #[test]
    fn test_scan_with_path() {
        let cli = parse(&["scan", "C:\\Users"]);
        match cli.command {
            Some(Command::Scan { path, .. }) => {
                assert_eq!(path, Some(PathBuf::from("C:\\Users")));
            }
            other => panic!("Expected Scan command, got {other:?}"),
        }
    }

    #[test]
    fn test_scan_force() {
        let cli = parse(&["scan", "--force"]);
        match cli.command {
            Some(Command::Scan { force, .. }) => assert!(force),
            other => panic!("Expected Scan command, got {other:?}"),
        }
    }

    #[test]
    fn test_scan_force_short() {
        let cli = parse(&["scan", "-f"]);
        match cli.command {
            Some(Command::Scan { force, .. }) => assert!(force),
            other => panic!("Expected Scan command, got {other:?}"),
        }
    }

    #[test]
    fn test_scan_force_with_path() {
        let cli = parse(&["scan", "-f", "D:\\"]);
        match cli.command {
            Some(Command::Scan { path, force }) => {
                assert!(force);
                assert_eq!(path, Some(PathBuf::from("D:\\")));
            }
            other => panic!("Expected Scan command, got {other:?}"),
        }
    }

    // ── Stats subcommand ──────────────────────────────────────────

    #[test]
    fn test_stats() {
        let cli = parse(&["stats"]);
        assert!(matches!(cli.command, Some(Command::Stats)));
    }

    // ── Volumes subcommand ────────────────────────────────────────

    #[test]
    fn test_volumes_defaults() {
        let cli = parse(&["volumes"]);
        match cli.command {
            Some(Command::Volumes { detailed }) => assert!(!detailed),
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    #[test]
    fn test_volumes_detailed() {
        let cli = parse(&["volumes", "--detailed"]);
        match cli.command {
            Some(Command::Volumes { detailed }) => assert!(detailed),
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    #[test]
    fn test_volumes_detailed_short() {
        let cli = parse(&["volumes", "-d"]);
        match cli.command {
            Some(Command::Volumes { detailed }) => assert!(detailed),
            other => panic!("Expected Volumes command, got {other:?}"),
        }
    }

    // ── Detect subcommand ─────────────────────────────────────────

    #[test]
    fn test_detect() {
        let cli = parse(&["detect"]);
        assert!(matches!(cli.command, Some(Command::Detect)));
    }

    // ── Reset subcommand ──────────────────────────────────────────

    #[test]
    fn test_reset_defaults() {
        let cli = parse(&["reset"]);
        match cli.command {
            Some(Command::Reset { force }) => assert!(!force),
            other => panic!("Expected Reset command, got {other:?}"),
        }
    }

    #[test]
    fn test_reset_force() {
        let cli = parse(&["reset", "--force"]);
        match cli.command {
            Some(Command::Reset { force }) => assert!(force),
            other => panic!("Expected Reset command, got {other:?}"),
        }
    }

    #[test]
    fn test_reset_force_short() {
        let cli = parse(&["reset", "-f"]);
        match cli.command {
            Some(Command::Reset { force }) => assert!(force),
            other => panic!("Expected Reset command, got {other:?}"),
        }
    }

    // ── Prune subcommand ──────────────────────────────────────────

    #[test]
    fn test_prune() {
        let cli = parse(&["prune"]);
        assert!(matches!(cli.command, Some(Command::Prune)));
    }

    // ── Completion subcommand ─────────────────────────────────────

    #[test]
    fn test_completion_bash() {
        let cli = parse(&["completion", "bash"]);
        match cli.command {
            Some(Command::Completion { shell, install }) => {
                assert!(matches!(shell, Shell::Bash));
                assert!(!install);
            }
            other => panic!("Expected Completion command, got {other:?}"),
        }
    }

    #[test]
    fn test_completion_powershell() {
        let cli = parse(&["completion", "powershell"]);
        match cli.command {
            Some(Command::Completion { shell, .. }) => {
                assert!(matches!(shell, Shell::PowerShell));
            }
            other => panic!("Expected Completion command, got {other:?}"),
        }
    }

    #[test]
    fn test_completion_with_install() {
        let cli = parse(&["completion", "bash", "--install"]);
        match cli.command {
            Some(Command::Completion { install, .. }) => assert!(install),
            other => panic!("Expected Completion command, got {other:?}"),
        }
    }

    #[test]
    fn test_completion_install_short() {
        let cli = parse(&["completion", "bash", "-I"]);
        match cli.command {
            Some(Command::Completion { install, .. }) => assert!(install),
            other => panic!("Expected Completion command, got {other:?}"),
        }
    }

    #[test]
    fn test_completion_missing_shell_arg() {
        parse_err(&["completion"]);
    }

    #[test]
    fn test_completion_invalid_shell() {
        parse_err(&["completion", "invalid"]);
    }

    // ── Global flags ──────────────────────────────────────────────

    #[test]
    fn test_verbose_flag() {
        let cli = parse(&["-v"]);
        assert!(cli.verbose);
    }

    #[test]
    fn test_verbose_long_flag() {
        let cli = parse(&["--verbose"]);
        assert!(cli.verbose);
    }

    #[test]
    fn test_verbose_with_subcommand() {
        let cli = parse(&["-v", "start"]);
        assert!(cli.verbose);
        assert!(matches!(cli.command, Some(Command::Start { .. })));
    }

    #[test]
    fn test_verbose_after_subcommand() {
        let cli = parse(&["start", "-v"]);
        assert!(cli.verbose);
        assert!(matches!(cli.command, Some(Command::Start { .. })));
    }

    #[test]
    fn test_log_level_error() {
        let cli = parse(&["-l", "error"]);
        assert_eq!(cli.log_level, Some(LogLevel::Error));
    }

    #[test]
    fn test_log_level_warn() {
        let cli = parse(&["--log", "warn"]);
        assert_eq!(cli.log_level, Some(LogLevel::Warn));
    }

    #[test]
    fn test_log_level_info() {
        let cli = parse(&["-l", "info"]);
        assert_eq!(cli.log_level, Some(LogLevel::Info));
    }

    #[test]
    fn test_log_level_debug() {
        let cli = parse(&["-l", "debug"]);
        assert_eq!(cli.log_level, Some(LogLevel::Debug));
    }

    #[test]
    fn test_log_level_trace() {
        let cli = parse(&["-l", "trace"]);
        assert_eq!(cli.log_level, Some(LogLevel::Trace));
    }

    #[test]
    fn test_log_level_invalid() {
        parse_err(&["-l", "invalid"]);
    }

    #[test]
    fn test_log_level_with_subcommand() {
        let cli = parse(&["-l", "debug", "scan"]);
        assert_eq!(cli.log_level, Some(LogLevel::Debug));
        assert!(matches!(cli.command, Some(Command::Scan { .. })));
    }

    #[test]
    fn test_log_level_after_subcommand() {
        let cli = parse(&["scan", "-l", "trace"]);
        assert_eq!(cli.log_level, Some(LogLevel::Trace));
    }

    #[test]
    fn test_verbose_and_log_level() {
        let cli = parse(&["-v", "-l", "warn"]);
        assert!(cli.verbose);
        assert_eq!(cli.log_level, Some(LogLevel::Warn));
    }

    // ── Invalid arguments ─────────────────────────────────────────

    #[test]
    fn test_unknown_subcommand() {
        parse_err(&["unknown"]);
    }

    #[test]
    fn test_unknown_flag() {
        parse_err(&["--nonexistent"]);
    }

    // ── command_factory ───────────────────────────────────────────

    #[test]
    fn test_command_factory_debug_assert() {
        DaemonCli::command().debug_assert();
    }

    // ── apply_cli_args ────────────────────────────────────────────

    #[test]
    fn test_apply_cli_args_no_overrides_preserves_defaults() {
        let mut config = Config::default();
        let default_config = Config::default();

        apply_cli_args(&mut config, None, false, None);

        assert_eq!(
            config.daemon.log_level, default_config.daemon.log_level,
            "Log level should remain at default when no override provided"
        );
        assert_eq!(
            config.daemon.verbose, default_config.daemon.verbose,
            "Verbose should remain at default when no override provided"
        );
        assert!(
            !config.daemon.force_clean_scan,
            "Force clean scan should remain false when no override provided"
        );
        assert!(!config.daemon.verbose, "Verbose should be false by default");
    }

    #[test]
    fn test_apply_cli_args_log_level_override() {
        let mut config = Config::default();
        apply_cli_args(&mut config, Some(LogLevel::Trace), false, None);
        assert_eq!(config.daemon.log_level, LogLevel::Trace);
    }

    #[test]
    fn test_apply_cli_args_verbose_sets_debug() {
        let mut config = Config::default();
        config.daemon.log_level = LogLevel::Info;
        apply_cli_args(&mut config, None, true, None);
        assert!(config.daemon.verbose);
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
    }

    #[test]
    fn test_apply_cli_args_verbose_does_not_downgrade_from_trace() {
        let mut config = Config::default();
        config.daemon.log_level = LogLevel::Trace;
        apply_cli_args(&mut config, None, true, None);
        assert!(config.daemon.verbose);
        // Trace is more verbose than Debug, so it should stay as Trace
        assert_eq!(config.daemon.log_level, LogLevel::Trace);
    }

    #[test]
    fn test_apply_cli_args_verbose_does_not_downgrade_from_debug() {
        let mut config = Config::default();
        config.daemon.log_level = LogLevel::Debug;
        apply_cli_args(&mut config, None, true, None);
        assert!(config.daemon.verbose);
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
    }

    #[test]
    fn test_apply_cli_args_verbose_upgrades_from_error() {
        let mut config = Config::default();
        config.daemon.log_level = LogLevel::Error;
        apply_cli_args(&mut config, None, true, None);
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
    }

    #[test]
    fn test_apply_cli_args_verbose_upgrades_from_warn() {
        let mut config = Config::default();
        config.daemon.log_level = LogLevel::Warn;
        apply_cli_args(&mut config, None, true, None);
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
    }

    #[test]
    fn test_apply_cli_args_force_clean_scan_true() {
        let mut config = Config::default();
        apply_cli_args(&mut config, None, false, Some(true));
        assert!(config.daemon.force_clean_scan);
    }

    #[test]
    fn test_apply_cli_args_force_clean_scan_false_does_not_enable() {
        let mut config = Config::default();
        assert!(!config.daemon.force_clean_scan, "Default should be false");
        apply_cli_args(&mut config, None, false, Some(false));
        assert!(
            !config.daemon.force_clean_scan,
            "Passing Some(false) should not enable force_clean_scan"
        );
    }

    #[test]
    fn test_apply_cli_args_force_clean_scan_none_preserves_existing_true() {
        let mut config = Config::default();
        config.daemon.force_clean_scan = true;
        apply_cli_args(&mut config, None, false, None);
        assert!(
            config.daemon.force_clean_scan,
            "Passing None should preserve existing force_clean_scan=true"
        );
    }

    #[test]
    fn test_apply_cli_args_all_overrides() {
        let mut config = Config::default();
        apply_cli_args(&mut config, Some(LogLevel::Trace), true, Some(true));
        // Log level from explicit arg takes precedence, verbose won't downgrade
        assert_eq!(config.daemon.log_level, LogLevel::Trace);
        assert!(config.daemon.verbose);
        assert!(config.daemon.force_clean_scan);
    }

    #[test]
    fn test_apply_cli_args_log_level_then_verbose() {
        // When both log_level and verbose are set, log_level is applied first,
        // then verbose may upgrade it
        let mut config = Config::default();
        apply_cli_args(&mut config, Some(LogLevel::Warn), true, None);
        // Warn is less verbose than Debug, so verbose should upgrade to Debug
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
    }

    // ── reset_database ────────────────────────────────────────────

    #[test]
    fn test_reset_database_nonexistent_path_is_noop() {
        let nonexistent = Path::new("Z:\\nonexistent\\db.sqlite");
        assert!(!nonexistent.exists(), "Path should not exist before test");
        reset_database_with_running_check(nonexistent, true, false)
            .expect("reset_database should succeed for nonexistent path");
        assert!(
            !nonexistent.exists(),
            "Nonexistent path should still not exist after reset"
        );
    }

    #[test]
    fn test_reset_database_force_deletes_file() {
        let temp = tempfile::tempdir().expect("Failed to create temp directory");
        let db_path = temp.path().join("test.db");
        std::fs::write(&db_path, "dummy database content").expect("Failed to write file");
        assert!(db_path.exists(), "Database file should exist before reset");

        reset_database_with_running_check(&db_path, true, false).expect("reset_database with force should succeed");
        assert!(!db_path.exists(), "Database file should be deleted after forced reset");
        // Parent directory should still exist
        assert!(temp.path().exists(), "Parent directory should not be deleted");
    }

    #[test]
    fn test_reset_database_force_only_deletes_target_file() {
        let temp = tempfile::tempdir().expect("Failed to create temp directory");
        let db_path = temp.path().join("test.db");
        let other_file = temp.path().join("other.txt");
        std::fs::write(&db_path, "database").expect("Failed to write db file");
        std::fs::write(&other_file, "keep me").expect("Failed to write other file");

        reset_database_with_running_check(&db_path, true, false).expect("reset_database should succeed");
        assert!(!db_path.exists(), "Database should be deleted");
        assert!(other_file.exists(), "Other files should not be affected");
        assert_eq!(
            std::fs::read_to_string(&other_file).expect("Failed to read other file"),
            "keep me",
            "Other file content should be untouched"
        );
    }
}

#[cfg(test)]
mod test_reset_database_safety {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;

    use super::*;

    #[test]
    fn reset_database_removes_wal_and_shm_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.db");
        let wal_path = temp.path().join("filefind.db-wal");
        let shm_path = temp.path().join("filefind.db-shm");
        let unrelated_path = temp.path().join("keep.txt");

        std::fs::write(&db_path, b"db").unwrap();
        std::fs::write(&wal_path, b"wal").unwrap();
        std::fs::write(&shm_path, b"shm").unwrap();
        std::fs::write(&unrelated_path, b"keep").unwrap();

        reset_database_with_running_check(&db_path, true, false).unwrap();

        assert!(!db_path.exists(), "database file should be deleted");
        assert!(!wal_path.exists(), "WAL sidecar should be deleted");
        assert!(!shm_path.exists(), "SHM sidecar should be deleted");
        assert!(unrelated_path.exists(), "unrelated files should stay intact");
    }

    #[test]
    fn reset_database_refuses_while_daemon_is_running() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.db");
        let wal_path = temp.path().join("filefind.db-wal");
        let shm_path = temp.path().join("filefind.db-shm");

        std::fs::write(&db_path, b"db").unwrap();
        std::fs::write(&wal_path, b"wal").unwrap();
        std::fs::write(&shm_path, b"shm").unwrap();

        let error = reset_database_with_running_check(&db_path, true, true)
            .expect_err("reset must refuse while daemon is running");
        assert!(
            error.to_string().contains("filefindd stop"),
            "error should tell user how to stop the daemon: {error}"
        );
        assert!(db_path.exists(), "database file must remain untouched");
        assert!(wal_path.exists(), "WAL sidecar must remain untouched");
        assert!(shm_path.exists(), "SHM sidecar must remain untouched");
    }

    #[test]
    fn reset_database_files_removes_orphaned_sidecars_when_main_file_missing() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("filefind.redb");
        let wal_path = temp.path().join("filefind.redb-wal");
        let shm_path = temp.path().join("filefind.redb-shm");

        std::fs::write(&wal_path, b"wal").unwrap();
        std::fs::write(&shm_path, b"shm").unwrap();

        reset_database_with_running_check(&db_path, true, false).unwrap();

        assert!(!wal_path.exists(), "orphaned WAL sidecar should be deleted");
        assert!(!shm_path.exists(), "orphaned SHM sidecar should be deleted");
    }

    #[test]
    fn reset_persists_empty_redb_without_deleting_sibling_sqlite_backup_or_resurrecting_it() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("filefind.db");
        let redb_path = temp.path().join("filefind.redb");

        let connection = Connection::open(&legacy_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE volumes (
                     id INTEGER PRIMARY KEY,
                     serial_number TEXT NOT NULL UNIQUE,
                     label TEXT,
                     mount_point TEXT NOT NULL,
                     volume_type TEXT NOT NULL,
                     is_online INTEGER NOT NULL DEFAULT 1,
                     last_scan_time INTEGER,
                     last_usn INTEGER
                 );
                 CREATE TABLE files (
                     id INTEGER PRIMARY KEY,
                     volume_id INTEGER NOT NULL,
                     parent_id INTEGER,
                     name TEXT NOT NULL,
                     full_path TEXT NOT NULL UNIQUE,
                     is_directory INTEGER NOT NULL DEFAULT 0,
                     size INTEGER NOT NULL DEFAULT 0,
                     created_time INTEGER,
                     modified_time INTEGER,
                     mft_reference INTEGER
                 );
                 INSERT INTO volumes VALUES (1, 'SER-1', 'Data', '/data', 'local', 1, NULL, NULL);
                 INSERT INTO files VALUES (1, 1, NULL, 'old.txt', '/data/old.txt', 0, 10, NULL, NULL, NULL);",
            )
            .unwrap();
        drop(connection);
        let legacy_bytes = std::fs::read(&legacy_path).unwrap();

        // First migrate so filefind.redb has the legacy row.
        let migrated = filefind_common::Database::open(&redb_path).unwrap();
        assert_eq!(migrated.get_stats().unwrap().total_files, 1);
        drop(migrated);

        // Resetting filefind.redb keeps filefind.db intact and persists an empty initialized index.
        reset_database_with_running_check(&redb_path, true, false).unwrap();
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            legacy_bytes,
            "legacy SQLite backup must remain untouched"
        );
        assert!(
            filefind_common::Database::pending_migration(&redb_path)
                .unwrap()
                .is_none(),
            "reset index must not report pending migration"
        );

        let reopened = filefind_common::Database::open(&redb_path).unwrap();
        assert_eq!(
            reopened.get_stats().unwrap().total_files,
            0,
            "reset must not resurrect legacy SQLite data on subsequent opens"
        );
        drop(reopened);

        // Refuses resetting when the override path itself points directly to the SQLite backup.
        let error = reset_database_with_running_check(&legacy_path, true, false)
            .expect_err("reset must refuse deleting a direct SQLite override");
        assert!(error.to_string().contains("SQLite backup"), "{error}");
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            legacy_bytes,
            "SQLite override must stay untouched after refused reset"
        );
    }
}

#[cfg(test)]
mod test_migrate_and_pending_reporting {
    use cli_tools_db::legacy_sqlite::rusqlite::Connection;

    use super::*;

    fn create_legacy_filefind_sqlite(path: &Path) {
        let connection = Connection::open(path).expect("create legacy filefind sqlite");
        connection
            .execute_batch(
                "CREATE TABLE volumes (
                     id INTEGER PRIMARY KEY,
                     serial_number TEXT NOT NULL UNIQUE,
                     label TEXT,
                     mount_point TEXT NOT NULL,
                     volume_type TEXT NOT NULL,
                     is_online INTEGER NOT NULL DEFAULT 1,
                     last_scan_time INTEGER,
                     last_usn INTEGER
                 );
                 CREATE TABLE files (
                     id INTEGER PRIMARY KEY,
                     volume_id INTEGER NOT NULL,
                     parent_id INTEGER,
                     name TEXT NOT NULL,
                     full_path TEXT NOT NULL UNIQUE,
                     is_directory INTEGER NOT NULL DEFAULT 0,
                     size INTEGER NOT NULL DEFAULT 0,
                     created_time INTEGER,
                     modified_time INTEGER,
                     mft_reference INTEGER
                 );
                 INSERT INTO volumes VALUES (1, 'SER-1', 'Data', '/data', 'local', 1, NULL, NULL);
                 INSERT INTO files VALUES (1, 1, NULL, 'note.txt', '/data/note.txt', 0, 42, NULL, NULL, NULL);",
            )
            .expect("seed legacy filefind sqlite");
    }

    #[test]
    fn stats_and_volumes_report_pending_migration_and_migrate_imports_without_scanning() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("filefind.db");
        let redb_path = temp.path().join("filefind.redb");
        create_legacy_filefind_sqlite(&legacy_path);

        let mut config = Config::default();
        config.daemon.database_path = Some(redb_path.clone());

        let stats_error =
            commands::show_stats(&config).expect_err("show_stats must report pending migration instead of missing DB");
        assert!(stats_error.to_string().contains("filefindd migrate"), "{stats_error}");
        assert!(!redb_path.exists(), "show_stats must not create filefind.redb");

        let volumes_error = commands::list_volumes(&redb_path, false)
            .expect_err("list_volumes must report pending migration instead of missing DB");
        assert!(
            volumes_error.to_string().contains("filefindd migrate"),
            "{volumes_error}"
        );
        assert!(!redb_path.exists(), "list_volumes must not create filefind.redb");

        commands::migrate_database(&config).expect("migrate_database should succeed");
        assert!(redb_path.is_file(), "migrate_database should create filefind.redb");

        commands::show_stats(&config).expect("show_stats should succeed after migration");
        commands::list_volumes(&redb_path, false).expect("list_volumes should succeed after migration");
    }

    #[test]
    fn prune_reports_pending_migration_without_creating_redb() {
        let temp = tempfile::tempdir().unwrap();
        let legacy_path = temp.path().join("filefind.db");
        let redb_path = temp.path().join("filefind.redb");
        create_legacy_filefind_sqlite(&legacy_path);

        let mut config = Config::default();
        config.daemon.database_path = Some(redb_path.clone());

        let error = run_prune(&config).expect_err("run_prune must report pending migration instead of missing DB");
        assert!(error.to_string().contains("filefindd migrate"), "{error}");
        assert!(!redb_path.exists(), "run_prune must not create filefind.redb");

        config.daemon.database_path = Some(legacy_path);
        let override_error =
            run_prune(&config).expect_err("run_prune must report pending migration on legacy .db override");
        assert!(
            override_error.to_string().contains("filefindd migrate"),
            "{override_error}"
        );
        assert!(
            !redb_path.exists(),
            "run_prune must not migrate legacy .db override directly"
        );
    }

    #[test]
    fn prune_resolves_legacy_db_override_to_migrated_redb() {
        let temp = tempfile::tempdir().unwrap();
        let mount_dir = temp.path().join("mounted");
        std::fs::create_dir_all(&mount_dir).unwrap();
        let missing_file = mount_dir.join("gone.txt");

        let legacy_path = temp.path().join("custom.db");
        let redb_path = temp.path().join("custom.redb");
        create_legacy_filefind_sqlite(&legacy_path);

        let mut config = Config::default();
        config.daemon.database_path = Some(legacy_path.clone());
        commands::migrate_database(&config).expect("migrate_database should migrate custom.db to custom.redb");

        let database = filefind_common::Database::open(&redb_path).unwrap();
        let volume_id = database
            .upsert_volume(&filefind_common::IndexedVolume::new(
                "SER-PRUNE".to_string(),
                mount_dir.to_string_lossy().to_string(),
                filefind_common::VolumeType::Local,
            ))
            .unwrap();
        database
            .insert_file(&filefind_common::FileEntry::new(
                volume_id,
                "gone.txt".to_string(),
                missing_file.to_string_lossy().to_string(),
                false,
            ))
            .unwrap();
        drop(database);

        let legacy_bytes = std::fs::read(&legacy_path).unwrap();
        run_prune(&config).expect("run_prune should resolve custom.db to custom.redb");

        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            legacy_bytes,
            "legacy SQLite backup must remain untouched"
        );
        let reopened = filefind_common::Database::open(&redb_path).unwrap();
        assert!(
            reopened
                .get_file_by_path(&missing_file.to_string_lossy())
                .unwrap()
                .is_none(),
            "missing entry should be pruned from resolved redb destination"
        );
    }
}

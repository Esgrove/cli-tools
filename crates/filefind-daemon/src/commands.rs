//! Daemon control commands run from the command line.
//!
//! Starting the daemon in the foreground or background, stopping it through IPC,
//! and printing its status, the detected drives, the index statistics, and the indexed volumes.

#[cfg(not(windows))]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cli_tools_common::{format_number, print_cyan, print_error, print_green, print_yellow};
use colored::Colorize;
use filefind_common::{Config, DaemonStateInfo, Database, IpcClient};
use tracing::{error, info};

use crate::daemon::{Daemon, DaemonOptions};
#[cfg(windows)]
use crate::mft::detect_ntfs_volumes;
use crate::scanner::validate_configured_roots;

/// Start the daemon process.
///
/// This is the main entry point called from CLI.
///
/// # Errors
/// Returns an error if configured roots are invalid, runtime initialization fails, or daemon startup fails.
pub fn start_daemon(options: &DaemonOptions, config: &Config) -> Result<()> {
    validate_configured_roots(config)?;
    let mut daemon = Daemon::new(config.clone(), options.clone());

    if options.foreground {
        if config.daemon.verbose {
            print_cyan!("Starting daemon in foreground mode...");
        }

        // Run in foreground with tokio runtime
        tokio::runtime::Runtime::new()?.block_on(async {
            // Set up Ctrl+C handler
            let shutdown = daemon.shutdown_handle();
            tokio::spawn(async move {
                if let Err(error) = tokio::signal::ctrl_c().await {
                    error!("Failed to listen for Ctrl+C: {}", error);
                }
                info!("Received Ctrl+C, shutting down...");
                shutdown.store(true, Ordering::Relaxed);
            });

            daemon.run().await
        })
    } else {
        // Spawn a detached background process
        spawn_background_daemon(options.rescan, options.web)?;
        Ok(())
    }
}

/// Stop the running daemon.
pub fn stop_daemon() {
    print_cyan!("Stopping daemon...");

    let client = IpcClient::new();

    if !client.is_daemon_running() {
        print_yellow!("Daemon is not running");
        return;
    }

    match client.stop_daemon() {
        Ok(()) => {
            print_green!("Stop command sent to daemon");
            // Wait a moment and check if it stopped
            std::thread::sleep(std::time::Duration::from_millis(500));
            if client.is_daemon_running() {
                print_yellow!("Daemon is still running - it may take a moment to shut down");
            } else {
                print_green!("Daemon stopped");
            }
        }
        Err(error) => {
            print_error!("Failed to stop daemon: {}", error);
        }
    }
}

/// Show daemon status.
///
/// # Errors
/// Returns an error if database migration checks or database inspection fail.
pub fn show_status(config: &Config) -> Result<()> {
    println!("{}", "Filefind daemon status".bold());

    let client = IpcClient::new();

    // Try to get status from running daemon
    if let Ok(status) = client.get_status() {
        let state_str = match status.state {
            DaemonStateInfo::Running => "running".green(),
            DaemonStateInfo::Scanning => "scanning".cyan(),
            DaemonStateInfo::Starting => "starting".yellow(),
            DaemonStateInfo::Stopping => "stopping".yellow(),
            DaemonStateInfo::Stopped => "stopped".red(),
        };

        println!("  State:        {state_str}");
        println!("  Files:        {}", format_number(status.indexed_files));
        println!("  Directories:  {}", format_number(status.indexed_directories));
        println!("  Volumes:      {}", status.monitored_volumes);
        println!("  Uptime:       {}s", status.uptime_seconds);
        if status.is_paused {
            println!("  Paused:       {}", "yes".yellow());
        }
    } else {
        // Daemon not running - show database info if available
        println!("  State:        {}", "not running".red());

        let database_path = config.database_path();
        if let Some(pending) = Database::pending_migration(&database_path)? {
            println!();
            println!(
                "  Migration:    {}",
                pending.format_message("filefind", "filefindd migrate").yellow()
            );
        } else {
            let resolved = Database::resolve_paths(&database_path)?;
            if resolved.destination.exists() {
                let database = Database::open(&resolved.destination)?;
                let stats = database.get_stats()?;

                println!();
                println!("  {} (from database)", "Index Statistics".bold());
                println!("  Files:        {}", format_number(stats.total_files));
                println!("  Directories:  {}", format_number(stats.total_directories));
                println!("  Volumes:      {}", stats.volume_count);
            } else {
                println!();
                println!("  Database not found at: {}", resolved.destination.display());
                println!("  Run 'filefindd scan' to create the index.");
            }
        }
    }

    println!();

    let database_path = config.database_path();
    let display_path = Database::resolve_paths(&database_path).map_or(database_path, |resolved| resolved.destination);
    if display_path.exists() {
        println!("  Database:     {}", display_path.display());
        if let Ok(metadata) = std::fs::metadata(&display_path) {
            println!("  DB size:      {}", cli_tools_common::format_size(metadata.len()));
        }
    }

    Ok(())
}

/// Detect available drives on Windows or show configured index roots and accessibility on Unix.
pub fn detect_drives(config: &Config) {
    #[cfg(windows)]
    {
        let _ = config;
        println!("{}", "Detected Drives".bold());
        println!();

        let volumes = detect_ntfs_volumes();
        if volumes.is_empty() {
            println!("  No NTFS volumes detected");
        } else {
            println!("  NTFS volumes (fast MFT scanning available):");
            for letter in &volumes {
                println!("    {letter}:\\");
            }
        }
        let network_drives: Vec<char> = ('A'..='Z')
            .filter(|letter| cli_tools_common::is_network_path(Path::new(&format!("{letter}:\\"))))
            .collect();
        if !network_drives.is_empty() {
            println!();
            println!("  Network drives (directory walking and file watcher):");
            for letter in &network_drives {
                println!("    {letter}:\\");
            }
        }

        println!();
        print_cyan!("Run 'filefindd scan' to index all detected NTFS volumes");
        print_cyan!("Run 'filefindd scan <path>' to scan a specific directory");
    }

    #[cfg(not(windows))]
    {
        let config_path = Config::expected_config_path();
        println!("{}", "Configured Index Roots".bold());
        println!("  Config: {}", config_path.display());
        println!();

        if config.daemon.paths.is_empty() {
            println!("  No paths configured in [daemon].paths.");
            println!();
            println!("  Add explicit absolute directories to {}:", config_path.display());
            println!("    [daemon]");
            println!("    paths = [\"/Users/you/Documents\", \"/Volumes/Media\"]");
        } else {
            for root in &config.daemon.paths {
                let path = Path::new(root);
                let status = if !path.is_absolute() {
                    "invalid (must be absolute)".red().to_string()
                } else if path.is_dir() {
                    "accessible".green().to_string()
                } else {
                    "inaccessible".yellow().to_string()
                };
                println!("  {root}  [{status}]");
            }
        }

        println!();
        print_cyan!("Run 'filefindd scan' to index all configured paths");
        print_cyan!("Run 'filefindd scan <path>' to scan a specific directory");
    }
}

/// Show index statistics.
///
/// # Errors
/// Returns an error if migration is pending, opening the database fails, or reading statistics fails.
pub fn show_stats(config: &Config) -> Result<()> {
    let database_path = config.database_path();
    if let Some(pending) = Database::pending_migration(&database_path)? {
        anyhow::bail!("{}", pending.format_message("filefind", "filefindd migrate"));
    }

    let resolved = Database::resolve_paths(&database_path)?;
    if !resolved.destination.exists() {
        print_error!("Database not found at: {}", resolved.destination.display());
        println!("Run 'filefindd scan' to create the index.");
        return Ok(());
    }

    let database = Database::open(&resolved.destination)?;
    let stats = database.get_stats()?;

    println!("{}", "Filefind index".bold());
    println!("  Files:          {}", format_number(stats.total_files));
    println!("  Directories:    {}", format_number(stats.total_directories));
    println!("  Volumes:        {}", stats.volume_count);
    println!("  Total size:     {}", cli_tools_common::format_size(stats.total_size));
    println!();
    println!("  Database:       {}", resolved.destination.display());

    // Show database file size
    if let Ok(metadata) = std::fs::metadata(&resolved.destination) {
        println!("  DB file size:   {}", cli_tools_common::format_size(metadata.len()));
    }

    Ok(())
}

/// List indexed volumes.
///
/// # Errors
/// Returns an error if migration is pending, opening the database fails, or querying volumes fails.
pub fn list_volumes(database_path: &Path, detailed: bool) -> Result<()> {
    if let Some(pending) = Database::pending_migration(database_path)? {
        anyhow::bail!("{}", pending.format_message("filefind", "filefindd migrate"));
    }

    let resolved = Database::resolve_paths(database_path)?;
    if !resolved.destination.exists() {
        print_error!("Database not found at: {}", resolved.destination.display());
        println!("Run 'filefindd scan' to create the index.");
        return Ok(());
    }

    let database = Database::open(&resolved.destination)?;
    let volumes = database.get_all_volumes()?;

    if volumes.is_empty() {
        println!("No volumes indexed yet.");
        println!("Run 'filefindd scan' to index your drives.");
        return Ok(());
    }

    println!("{}", "Indexed Volumes:".bold());

    for volume in &volumes {
        let status = if volume.is_online {
            "online".green()
        } else {
            "offline".red()
        };

        println!("  {} ({}) - {}", volume.mount_point.bold(), volume.volume_type, status);

        if detailed {
            if let Some(ref label) = volume.label {
                println!("    Label: {label}");
            }
            println!("    Serial: {}", volume.serial_number);
            if let Some(last_scan) = volume.last_scan_time {
                println!("    Last scan: {last_scan:?}");
            }
            if let Some(usn) = volume.last_usn {
                println!("    Last USN: {usn}");
            }
            println!();
        }
    }

    Ok(())
}

/// Explicitly migrate a legacy `SQLite` filefind index into `filefind.redb`
/// without scanning or starting the daemon.
///
/// # Errors
/// Returns an error if a legacy daemon is running or if migrating the index fails.
pub fn migrate_database(config: &Config) -> Result<()> {
    let database_path = config.database_path();
    let resolved = Database::resolve_paths(&database_path)?;
    let database = Database::open(&database_path)?;
    let stats = database.get_stats()?;
    print_green!(
        "Index ready at {}: {} file(s), {} directory(s), {} volume(s)",
        resolved.destination.display(),
        format_number(stats.total_files),
        format_number(stats.total_directories),
        stats.volume_count
    );
    Ok(())
}

/// Spawn the daemon as a detached background process.
///
/// This function spawns a new instance of the daemon executable with the `-f` (foreground)
/// flag, but detached from the current console. The spawned process runs independently
/// and survives after this process exits.
///
/// # Platform Support
///
/// - **Windows**: Uses `DETACHED_PROCESS` and `CREATE_NO_WINDOW` creation flags
/// - **Unix**: Uses a new process group with detached standard streams
fn spawn_background_daemon(rescan: bool, web: bool) -> Result<()> {
    let client = IpcClient::new();
    if client.is_daemon_running() {
        anyhow::bail!("Daemon is already running");
    }

    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;

    // Run in foreground mode in the detached process
    let mut command = Command::new(&exe_path);
    command.arg("start").arg("-f");

    if rescan {
        command.arg("--rescan");
    }
    if web {
        command.arg("--web");
    }

    // Detach from console and create without a window
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    // Detach from the terminal's process group and standard streams
    #[cfg(not(windows))]
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = command.spawn().context("Failed to spawn background daemon process")?;
    let pid = child.id();

    // Poll briefly so immediate startup failures (such as a bind conflict) surface to the caller.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if client.is_daemon_running() {
            break;
        }
        if let Some(status) = child.try_wait().context("Failed to check background daemon status")? {
            anyhow::bail!("Background daemon exited immediately with status {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    print_green!("Daemon started in background (PID: {})", pid);
    print_cyan!("Use 'filefindd status' to check daemon status");
    print_cyan!("Use 'filefindd stop' to stop the daemon");

    Ok(())
}

#[cfg(test)]
mod test_commands {
    use filefind_common::{FileEntry, IndexedVolume, VolumeType};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_list_volumes_no_database() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let nonexistent_path = temp_dir.path().join("nonexistent.db");

        // Should not panic, prints error message
        let result = list_volumes(&nonexistent_path, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_list_volumes_empty_database() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");

        // Create an empty database
        let _database = Database::open(&db_path).expect("Failed to create database");

        let result = list_volumes(&db_path, false);
        assert!(result.is_ok());
    }

    #[test]
    fn test_list_volumes_with_volumes() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("test.db");

        let database = Database::open(&db_path).expect("Failed to create database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-LIST".to_string(),
            label: Some("TestDrive".to_string()),
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: Some(12345),
        };
        database.upsert_volume(&volume).expect("Failed to upsert volume");
        drop(database);

        // Non-detailed
        let result = list_volumes(&db_path, false);
        assert!(result.is_ok());

        // Detailed
        let result = list_volumes(&db_path, true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_list_volumes_detailed_with_all_fields() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("detailed.db");

        let database = Database::open(&db_path).expect("Failed to create database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-DETAIL".to_string(),
            label: Some("DetailedVol".to_string()),
            mount_point: "D:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: false,
            last_scan_time: Some(std::time::SystemTime::now()),
            last_usn: Some(99999),
        };
        database.upsert_volume(&volume).expect("Failed to upsert volume");

        // Also add a volume without optional fields
        let volume2 = IndexedVolume {
            id: None,
            serial_number: "SN-NOLABEL".to_string(),
            label: None,
            mount_point: "E:".to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        database.upsert_volume(&volume2).expect("Failed to upsert volume2");
        drop(database);

        let result = list_volumes(&db_path, true);
        assert!(result.is_ok());
    }

    #[test]
    fn test_show_stats_no_database() {
        let mut config = Config::default();
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        config.daemon.database_path = Some(temp_dir.path().join("nonexistent.db"));

        let result = show_stats(&config);
        assert!(result.is_ok());
    }

    #[test]
    fn test_show_stats_with_database() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let db_path = temp_dir.path().join("stats.db");

        let database = Database::open(&db_path).expect("Failed to create database");
        let volume = IndexedVolume {
            id: None,
            serial_number: "SN-STATS".to_string(),
            label: None,
            mount_point: "C:".to_string(),
            volume_type: VolumeType::Ntfs,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        };
        let volume_id = database.upsert_volume(&volume).expect("Failed to upsert volume");

        let entry = FileEntry {
            id: None,
            volume_id,
            parent_id: None,
            name: "stats_test.txt".to_string(),
            full_path: "C:\\stats_test.txt".to_string(),
            size: 2048,
            is_directory: false,
            created_time: None,
            modified_time: None,
            mft_reference: None,
        };
        database.insert_file(&entry).expect("Failed to insert file");
        drop(database);

        let mut config = Config::default();
        config.daemon.database_path = Some(db_path);

        let result = show_stats(&config);
        assert!(result.is_ok());
    }

    #[test]
    fn test_detect_drives_does_not_panic() {
        // Just verify it runs without panic (output depends on system)
        detect_drives(&Config::default());
    }
}

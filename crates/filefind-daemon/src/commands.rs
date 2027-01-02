//! Daemon control commands run from the command line.
//!
//! Starting the daemon in the foreground or background, stopping it through IPC,
//! printing its status, the detected drives, the index statistics, and the indexed volumes,
//! and removing an indexed volume.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cli_tools_common::{
    detach_process, format_number, get_user_confirmation, print_cyan, print_error, print_green, print_yellow,
};
use colored::Colorize;
use filefind_common::{Config, DaemonStateInfo, Database, IndexScope, IndexedVolume, IpcClient};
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
        spawn_background_daemon(options)?;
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

/// Have the running daemon scan its paths, since a scan next to it could undo the changes it follows.
///
/// # Errors
/// Returns an error if the daemon refuses the request, or if it cannot do the scan that was asked for,
/// which is a clean scan or a scan of a `path` outside the paths it indexes.
pub fn hand_scan_to_daemon(client: &IpcClient, path: Option<&Path>, force: bool, config: &Config) -> Result<()> {
    if force {
        anyhow::bail!("Cannot run a clean scan while filefindd is running. Stop it first with 'filefindd stop'.");
    }
    if let Some(path) = path {
        let absolute = std::path::absolute(path)
            .with_context(|| format!("Failed to resolve the absolute path of {}", path.display()))?;
        if !IndexScope::from_daemon_config(&config.daemon).is_included(&absolute.to_string_lossy(), None) {
            anyhow::bail!(
                "{} is not among the paths that the running filefindd indexes. Stop it first with 'filefindd stop'.",
                absolute.display()
            );
        }
    }
    client.rescan()?;
    print_green!("The running daemon scans its paths");
    Ok(())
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
        if database_path.exists() {
            let database = Database::open(&database_path)?;
            let stats = database.get_stats()?;

            println!();
            println!("  {} (from database)", "Index Statistics".bold());
            println!("  Files:        {}", format_number(stats.total_files));
            println!("  Directories:  {}", format_number(stats.total_directories));
            println!("  Volumes:      {}", stats.volume_count);
        } else {
            println!();
            println!("  Database not found at: {}", database_path.display());
            println!("  Run 'filefindd scan' to create the index.");
        }
    }

    println!();

    let display_path = config.database_path();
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
/// Returns an error if opening the database fails or reading statistics fails.
pub fn show_stats(config: &Config) -> Result<()> {
    let database_path = config.database_path();
    if !database_path.exists() {
        print_error!("Database not found at: {}", database_path.display());
        println!("Run 'filefindd scan' to create the index.");
        return Ok(());
    }

    let database = Database::open(&database_path)?;
    let stats = database.get_stats()?;

    println!("{}", "Filefind index".bold());
    println!("  Files:          {}", format_number(stats.total_files));
    println!("  Directories:    {}", format_number(stats.total_directories));
    println!("  Volumes:        {}", stats.volume_count);
    println!("  Total size:     {}", cli_tools_common::format_size(stats.total_size));
    println!();
    println!("  Database:       {}", database_path.display());

    // Show database file size
    if let Ok(metadata) = std::fs::metadata(&database_path) {
        println!("  DB file size:   {}", cli_tools_common::format_size(metadata.len()));
    }

    Ok(())
}

/// List indexed volumes.
///
/// # Errors
/// Returns an error if opening the database fails or querying volumes fails.
pub fn list_volumes(database_path: &Path, detailed: bool) -> Result<()> {
    if !database_path.exists() {
        print_error!("Database not found at: {}", database_path.display());
        println!("Run 'filefindd scan' to create the index.");
        return Ok(());
    }

    let database = Database::open(database_path)?;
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

        let id_label = volume.id.map_or_else(String::new, |id| format!("[{id}] "));
        println!(
            "  {id_label}{} ({}) - {}",
            volume.mount_point.bold(),
            volume.volume_type,
            status
        );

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

/// Remove an indexed volume and all of its entries from the index.
///
/// `selector` is the volume id that `filefindd volumes` prints or the volume's mount point.
/// The daemon keeps the index in memory, so the command refuses to run while it is running.
/// Without `force` it asks for confirmation first.
///
/// # Errors
/// Returns an error if the daemon is running, no volume matches, or the database operation fails.
pub fn remove_volume(database_path: &Path, selector: &str, force: bool) -> Result<()> {
    let daemon_running = IpcClient::new().is_daemon_running();
    remove_volume_with_running_check(database_path, selector, force, daemon_running)
}

/// Find the volume a `filefindd remove` selector names, by id first and then by mount point.
///
/// Mount points match without trailing separators, and on Windows without regard to letter case.
///
/// # Errors
/// Returns an error naming the indexed mount points when no volume matches.
fn select_volume<'a>(volumes: &'a [IndexedVolume], selector: &str) -> Result<&'a IndexedVolume> {
    let trimmed = selector.trim();
    if let Ok(id) = trimmed.parse::<i64>()
        && let Some(volume) = volumes.iter().find(|volume| volume.id == Some(id))
    {
        return Ok(volume);
    }
    let wanted = normalize_mount_point(trimmed);
    volumes
        .iter()
        .find(|volume| mount_points_equal(normalize_mount_point(&volume.mount_point), wanted))
        .with_context(|| {
            let known: Vec<&str> = volumes.iter().map(|volume| volume.mount_point.as_str()).collect();
            format!(
                "No indexed volume matches \"{trimmed}\". Indexed volumes: {}",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            )
        })
}

/// Remove a volume after checking whether the daemon is running, so tests can supply the check result.
fn remove_volume_with_running_check(
    database_path: &Path,
    selector: &str,
    force: bool,
    daemon_running: bool,
) -> Result<()> {
    if daemon_running {
        anyhow::bail!("Cannot remove a volume while filefindd is running. Stop it first with 'filefindd stop'.");
    }
    if !database_path.exists() {
        anyhow::bail!("Database not found at: {}", database_path.display());
    }

    let database = Database::open(database_path)?;
    let volumes = database.get_all_volumes()?;
    let volume = select_volume(&volumes, selector)?;
    let volume_id = volume
        .id
        .with_context(|| format!("Volume {} has no id", volume.mount_point))?;

    if !force {
        println!(
            "This removes the volume {} and all of its entries from the index at: {}",
            volume.mount_point.bold(),
            database_path.display()
        );
        if !get_user_confirmation("Are you sure?", false)? {
            println!("Aborted");
            return Ok(());
        }
    }

    match database.delete_volume(volume_id)? {
        Some(entry_count) => print_green!(
            "Removed volume {} and {} entries",
            volume.mount_point,
            format_number(u64::try_from(entry_count).unwrap_or(u64::MAX))
        ),
        None => print_yellow!("Volume {} was already removed", volume.mount_point),
    }
    Ok(())
}

/// Drop trailing path separators from a mount point, keeping a bare root such as "/".
fn normalize_mount_point(mount_point: &str) -> &str {
    let trimmed = mount_point.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() { mount_point } else { trimmed }
}

/// Compare two normalized mount points, ignoring letter case on Windows.
fn mount_points_equal(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.to_lowercase() == right.to_lowercase()
    } else {
        left == right
    }
}

/// Arguments of the detached process, which runs in the foreground with the options given to this one.
fn background_daemon_arguments(options: &DaemonOptions) -> Vec<&'static str> {
    let mut arguments = vec!["start", "-f"];
    if options.rescan {
        arguments.push("--rescan");
    }
    if options.web {
        arguments.push("--web");
    }
    if let Some(log_level) = options.log_level {
        arguments.extend(["--log", log_level.as_filter_str()]);
    }
    if options.verbose {
        arguments.push("--verbose");
    }
    arguments
}

/// Spawn the daemon as a detached background process.
///
/// This function spawns a new instance of the daemon executable with the `-f` (foreground)
/// flag, but detached from the current console. The spawned process runs independently
/// and survives after this process exits.
fn spawn_background_daemon(options: &DaemonOptions) -> Result<()> {
    let client = IpcClient::new();
    if client.is_daemon_running() {
        anyhow::bail!("Daemon is already running");
    }

    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;

    // Run in foreground mode in the detached process
    let mut command = Command::new(&exe_path);
    command.args(background_daemon_arguments(options));

    let mut child = detach_process(&mut command)
        .spawn()
        .context("Failed to spawn background daemon process")?;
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

#[cfg(test)]
mod test_remove_volume {
    use filefind_common::{FileEntry, VolumeType};
    use tempfile::TempDir;

    use super::*;

    fn volume(id: i64, mount_point: &str) -> IndexedVolume {
        IndexedVolume {
            id: Some(id),
            serial_number: format!("SN-{id}"),
            label: None,
            mount_point: mount_point.to_string(),
            volume_type: VolumeType::Local,
            is_online: true,
            last_scan_time: None,
            last_usn: None,
        }
    }

    /// Create a database with a kept drive volume and a stray scratch volume holding two entries.
    fn seeded_database(temp: &TempDir) -> (std::path::PathBuf, i64) {
        let db_path = temp.path().join("filefind.redb");
        let database = Database::open(&db_path).unwrap();
        let mut kept = volume(0, "C:");
        kept.id = None;
        database.upsert_volume(&kept).unwrap();
        let mut stray = volume(0, r"C:\Temp\scratch\root");
        stray.id = None;
        stray.serial_number = "SN-STRAY".to_string();
        let stray_id = database.upsert_volume(&stray).unwrap();
        for name in ["one.txt", "two.txt"] {
            let entry = FileEntry::new(stray_id, name.into(), format!(r"C:\Temp\scratch\root\{name}"), false);
            database.insert_file(&entry).unwrap();
        }
        drop(database);
        (db_path, stray_id)
    }

    #[test]
    fn selects_by_id_before_mount_point() {
        let volumes = [volume(1, "C:"), volume(2, "D:")];
        assert_eq!(select_volume(&volumes, "2").unwrap().mount_point, "D:");
        assert_eq!(select_volume(&volumes, " 1 ").unwrap().mount_point, "C:");
    }

    #[test]
    fn selects_by_mount_point_ignoring_trailing_separators() {
        let volumes = [volume(1, "C:"), volume(2, r"Z:\DATA")];
        assert_eq!(select_volume(&volumes, r"Z:\DATA\").unwrap().id, Some(2));
        assert_eq!(select_volume(&volumes, r"C:\").unwrap().id, Some(1));
    }

    #[test]
    #[cfg(windows)]
    fn selects_by_mount_point_ignoring_case_on_windows() {
        let volumes = [volume(1, r"Z:\DATA")];
        assert_eq!(select_volume(&volumes, r"z:\data").unwrap().id, Some(1));
    }

    #[test]
    fn unknown_selector_lists_the_indexed_mount_points() {
        let volumes = [volume(1, "C:"), volume(2, "D:")];
        let error = select_volume(&volumes, "E:").unwrap_err().to_string();
        assert!(error.contains("\"E:\""), "{error}");
        assert!(error.contains("C:, D:"), "{error}");
        assert!(select_volume(&volumes, "7").is_err());
    }

    #[test]
    fn removes_the_selected_volume_and_its_entries() {
        let temp = TempDir::new().unwrap();
        let (db_path, stray_id) = seeded_database(&temp);

        // Windows matches mount points ignoring case, other platforms need the exact case.
        let selector = if cfg!(windows) {
            r"c:\temp\scratch\root"
        } else {
            r"C:\Temp\scratch\root"
        };
        remove_volume_with_running_check(&db_path, selector, true, false).unwrap();

        let database = Database::open(&db_path).unwrap();
        let volumes = database.get_all_volumes().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].mount_point, "C:");
        assert_ne!(volumes[0].id, Some(stray_id));
        assert!(
            database
                .get_file_by_path(r"C:\Temp\scratch\root\one.txt")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn refuses_while_the_daemon_is_running() {
        let temp = TempDir::new().unwrap();
        let (db_path, stray_id) = seeded_database(&temp);

        let error = remove_volume_with_running_check(&db_path, &stray_id.to_string(), true, true).unwrap_err();
        assert!(error.to_string().contains("filefindd stop"), "{error}");
        assert_eq!(Database::open(&db_path).unwrap().get_all_volumes().unwrap().len(), 2);
    }

    #[test]
    fn missing_database_is_an_error_and_is_not_created() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("missing.redb");

        assert!(remove_volume_with_running_check(&db_path, "1", true, false).is_err());
        assert!(!db_path.exists());
    }
}

#[cfg(test)]
mod test_background_daemon_arguments {
    use filefind_common::LogLevel;

    use super::*;

    #[test]
    fn options_of_the_command_line_reach_the_background_daemon() {
        assert_eq!(background_daemon_arguments(&DaemonOptions::default()), ["start", "-f"]);

        let options = DaemonOptions {
            rescan: true,
            web: true,
            log_level: Some(LogLevel::Trace),
            verbose: true,
            ..Default::default()
        };
        assert_eq!(
            background_daemon_arguments(&options),
            ["start", "-f", "--rescan", "--web", "--log", "trace", "--verbose"]
        );
    }
}

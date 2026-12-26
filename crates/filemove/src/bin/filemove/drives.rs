//! Listing the drives with their types.

use cli_tools_common::{normalize_drive_name, print_warning};
use colored::Colorize;

use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::drives::{connected_drives, mixed_type_warnings};

/// Print every connected drive, and the configured ones that are not connected.
pub fn print_drives(config: &FilemoveConfig) {
    let drive_config = config.drive_config();
    let drives = connected_drives(&drive_config);

    println!(
        "{}",
        format!(
            "{:<34} {:<5} {:<11} {:>7} {:>7} {:>7}",
            "Drive", "Type", "Source", "Reading", "Writing", "Threads"
        )
        .bold()
    );
    for info in &drives {
        let limits = drive_config.limits(info.drive_type);
        println!(
            "{:<34} {:<5} {:<11} {:>7} {:>7} {:>7}{}",
            info.drive.names.join(" "),
            info.drive_type,
            info.origin,
            limits.read_jobs,
            limits.write_jobs,
            limits.threads,
            if limits.is_shared {
                "  one direction at a time"
            } else {
                ""
            }
        );
    }
    for (name, drive_type) in &config.drives {
        let normalized = normalize_drive_name(name);
        if !drives.iter().any(|info| info.drive.names.contains(&normalized)) {
            println!("{normalized:<34} {drive_type:<5} {:<11} not connected", "configured");
        }
    }
    for warning in mixed_type_warnings(&drives) {
        print_warning!("{warning}");
    }
}

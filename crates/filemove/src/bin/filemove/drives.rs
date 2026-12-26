//! Listing the drives with their types.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use cli_tools_common::{normalize_drive_name, print_warning};
use colored::Colorize;

use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::drives::mixed_type_warnings;
use cli_tools_filemove::{DriveInfo, DriveMap};

/// Longest wait for the drives. A connected share answers well within it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// Print every connected drive, and the configured ones that are not connected.
pub fn print_drives(config: &FilemoveConfig) {
    let map = Arc::new(DriveMap::new(config.drive_config()));
    let drives = find_drives(&map, roots(config));

    println!(
        "{}",
        format!(
            "{:<34} {:<5} {:<11} {:>7} {:>7} {:>7}",
            "Drive", "Type", "Source", "Reading", "Writing", "Threads"
        )
        .bold()
    );
    for info in &drives {
        let limits = map.config().limits(info.drive_type);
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

/// Resolve the roots at the same time, and leave out the ones that do not answer within [`ANSWER_TIMEOUT`].
fn find_drives(map: &Arc<DriveMap>, roots: Vec<PathBuf>) -> Vec<DriveInfo> {
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    let (sender, answers) = channel();
    for (position, root) in roots.into_iter().enumerate() {
        let map = Arc::clone(map);
        let sender = sender.clone();
        // Not joined, since an offline share can block the thread for much longer than the timeout.
        thread::spawn(move || {
            if let Some(info) = root.exists().then(|| map.find(&root).ok()).flatten() {
                let _ = sender.send((position, info));
            }
        });
    }
    drop(sender);
    let mut found = BTreeMap::new();
    while let Ok((position, info)) = answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        found.insert(position, info);
    }
    // A mapped share is found by its letter and by its path, and the letter comes first.
    let mut drives: Vec<DriveInfo> = Vec::new();
    for info in found.into_values() {
        let is_known = drives
            .iter()
            .any(|known| info.drive.names.iter().all(|name| known.drive.names.contains(name)));
        if !is_known {
            drives.push(info);
        }
    }
    drives
}

/// Roots of the drives that may exist: every drive letter on Windows, and the configured names.
fn roots(config: &FilemoveConfig) -> Vec<PathBuf> {
    let connected: Vec<PathBuf> = if cfg!(windows) {
        ('A'..='Z')
            .map(|letter| PathBuf::from(format!(r"{letter}:\")))
            .collect()
    } else {
        vec![PathBuf::from("/")]
    };
    let configured = config
        .drives
        .keys()
        .map(|name| PathBuf::from(format!("{}{}", normalize_drive_name(name), std::path::MAIN_SEPARATOR)));
    connected.into_iter().chain(configured).collect()
}

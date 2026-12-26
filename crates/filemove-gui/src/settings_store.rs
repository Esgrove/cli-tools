//! Changing the settings: the queue uses them at once, and a thread saves them to the user config file.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread;

use async_channel::Receiver;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::config_file::save_changes_at;
#[cfg(windows)]
use cli_tools_filemove::explorer::ExplorerIntegration;
use cli_tools_filemove::{DriveConfig, DriveInfo, JobQueue};

/// The settings of the queue and of the config file.
#[derive(Clone)]
pub struct SettingsStore {
    /// Uses the settings.
    queue: JobQueue,
    /// Takes the changes to the thread that saves them, which ends with the last sender.
    changes: Sender<SettingsChange>,
    /// Finds the connected drives, which blocks for seconds when a share is offline.
    pub find_drives: fn(&DriveConfig) -> Vec<DriveInfo>,
    /// Registers filemove in Explorer, unless the installation is unknown.
    #[cfg(windows)]
    pub explorer: Option<ExplorerIntegration>,
    /// Receives why the settings could not be saved.
    pub errors: Receiver<String>,
}

/// One change of the settings.
struct SettingsChange {
    /// The settings before it.
    previous: Arc<FilemoveConfig>,
    /// The settings after it.
    changed: FilemoveConfig,
}

impl SettingsStore {
    /// Create the store. Without a path the settings last only as long as the queue.
    pub fn new(queue: JobQueue, path: Option<PathBuf>, find_drives: fn(&DriveConfig) -> Vec<DriveInfo>) -> Self {
        let (changes, receiver) = channel::<SettingsChange>();
        let (sender, errors) = async_channel::unbounded();
        thread::spawn(move || {
            for change in receiver {
                let Some(path) = &path else { continue };
                if let Err(error) = save_changes_at(path, &change.previous, &change.changed) {
                    tracing::error!("Failed to save the settings: {error:#}");
                    let _ = sender.force_send(format!("The settings could not be saved: {error:#}"));
                }
            }
        });
        Self {
            queue,
            changes,
            find_drives,
            #[cfg(windows)]
            explorer: None,
            errors,
        }
    }

    /// The current settings.
    pub fn config(&self) -> Arc<FilemoveConfig> {
        self.queue.config()
    }

    /// Change the settings.
    pub fn change(&self, change: impl FnOnce(&mut FilemoveConfig)) {
        let previous = self.config();
        let mut changed = previous.as_ref().clone();
        change(&mut changed);
        if changed == *previous {
            return;
        }
        self.queue.set_config(changed.clone());
        let _ = self.changes.send(SettingsChange { previous, changed });
    }
}

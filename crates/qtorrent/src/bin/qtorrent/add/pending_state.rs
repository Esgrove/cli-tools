//! Persistent tracking for filtered torrents whose add succeeded before setup finished.
//!
//! When qBittorrent acknowledges adding a filtered torrent but excluded-file priority verification
//! or starting the torrent fails, this store records the server, info hash, original excluded file indices,
//! paused intent, and remaining step so a later run can resume only the unfinished setup
//! without resubmitting or mutating ordinary duplicates.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Environment variable overriding the persistent pending-setup state file path.
const PENDING_STATE_ENV: &str = "QTORRENT_PENDING_STATE";

/// File name of the persistent pending-setup state file inside the shared data directory.
const PENDING_STATE_FILENAME: &str = "qtorrent-pending-setup.json";

/// Persisted setup state for one filtered torrent on one qBittorrent server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingTorrentSetup {
    /// Lowercase `host:port` key identifying the qBittorrent server.
    pub(super) server: String,
    /// Lowercase torrent info hash.
    pub(super) info_hash: String,
    /// File indices excluded by filters when the torrent was added.
    pub(super) excluded_indices: Vec<usize>,
    /// Whether the original invocation requested the torrent to remain paused.
    pub(super) keep_paused: bool,
    /// Remaining setup stage to execute on retry.
    pub(super) stage: PendingSetupStage,
}

/// JSON-backed store of unfinished filtered torrent setups.
#[derive(Debug, Default)]
pub(super) struct PendingSetupStore {
    /// File path to persist updates to, or `None` when persistence is disabled or unavailable.
    path: Option<PathBuf>,
    /// Failure reason recorded when durable storage could not be resolved or loaded.
    unavailable_reason: Option<String>,
    /// Pending setup records across servers.
    entries: Vec<PendingTorrentSetup>,
}

/// Remaining setup step required for an acknowledged or in-flight filtered torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum PendingSetupStage {
    /// Setup intent was recorded before submitting the paused add, before server acknowledgement.
    SubmitPending,
    /// Excluded file priorities still need to be applied and verified before starting.
    VerifyPriorities,
    /// Excluded file priorities were already verified, and the torrent only needs to be started.
    StartTorrent,
}

impl PendingSetupStore {
    /// Load pending setup records from `explicit_path` or the default data directory.
    ///
    /// Under `cfg(test)`, persistence stays disabled unless `explicit_path`
    /// or `QTORRENT_PENDING_STATE` is provided, so unit tests never touch the user's real state file.
    pub(super) fn load(explicit_path: Option<&Path>) -> Self {
        let (path, mut unavailable_reason) = resolve_store_path(explicit_path);
        let Some(ref file_path) = path else {
            return Self {
                path: None,
                unavailable_reason,
                entries: Vec::new(),
            };
        };
        let entries = match std::fs::read_to_string(file_path) {
            Ok(content) => match serde_json::from_str::<Vec<PendingTorrentSetup>>(&content) {
                Ok(entries) => entries,
                Err(error) => {
                    cli_tools_common::print_yellow!(
                        "Could not parse pending qtorrent setup state at {}: {error}",
                        file_path.display()
                    );
                    unavailable_reason = Some(format!(
                        "Pending setup state at {} is corrupted: {error}",
                        file_path.display()
                    ));
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                cli_tools_common::print_yellow!(
                    "Could not read pending qtorrent setup state at {}: {error}",
                    file_path.display()
                );
                unavailable_reason = Some(format!(
                    "Could not read pending setup state at {}: {error}",
                    file_path.display()
                ));
                Vec::new()
            }
        };
        Self {
            path,
            unavailable_reason,
            entries,
        }
    }

    /// Look up an unfinished setup record for `server` and `info_hash`.
    #[must_use]
    pub(super) fn get(&self, server: &str, info_hash: &str) -> Option<&PendingTorrentSetup> {
        self.entries
            .iter()
            .find(|entry| entry.server == server && entry.info_hash == info_hash)
    }

    /// Insert or replace a pending setup record and durably persist the store before mutating memory.
    ///
    /// # Errors
    /// Returns an error if the store is unavailable or cannot be written atomically.
    pub(super) fn try_upsert(&mut self, record: PendingTorrentSetup) -> Result<()> {
        if let Some(ref reason) = self.unavailable_reason {
            anyhow::bail!("{reason}");
        }
        let mut updated = self.entries.clone();
        if let Some(existing) = updated
            .iter_mut()
            .find(|entry| entry.server == record.server && entry.info_hash == record.info_hash)
        {
            *existing = record;
        } else {
            updated.push(record);
        }
        save_entries(self.path.as_deref(), &updated)?;
        self.entries = updated;
        Ok(())
    }

    /// Insert or replace a pending setup record, warning instead of failing if persistence fails.
    pub(super) fn upsert(&mut self, record: PendingTorrentSetup) {
        if let Err(error) = self.try_upsert(record) {
            cli_tools_common::print_yellow!("Could not save pending qtorrent setup state: {error:#}");
        }
    }

    /// Remove the pending setup record for `server` and `info_hash`, persisting if one was removed.
    pub(super) fn remove(&mut self, server: &str, info_hash: &str) {
        let before = self.entries.len();
        self.entries
            .retain(|entry| !(entry.server == server && entry.info_hash == info_hash));
        if self.entries.len() != before
            && let Err(error) = save_entries(self.path.as_deref(), &self.entries)
        {
            cli_tools_common::print_yellow!("Could not save pending qtorrent setup state: {error:#}");
        }
    }
}

/// Build the normalized `host:port` key identifying a qBittorrent server.
#[must_use]
pub(super) fn server_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim().to_ascii_lowercase())
}

/// Atomically write pending setup records to disk, removing the file when no entries remain.
fn save_entries(path: Option<&Path>, entries: &[PendingTorrentSetup]) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if entries.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to remove {}", path.display()));
            }
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(entries).context("Failed to serialize pending setup state")?;
    cli_tools_common::write_atomically(path, json).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

/// Resolve the path of the pending-setup state file, respecting overrides and test isolation.
fn resolve_store_path(explicit_path: Option<&Path>) -> (Option<PathBuf>, Option<String>) {
    if let Some(path) = explicit_path {
        return (Some(path.to_path_buf()), None);
    }
    if let Some(override_path) = std::env::var_os(PENDING_STATE_ENV) {
        let path = (!override_path.is_empty()).then(|| PathBuf::from(override_path));
        return (path, None);
    }
    if cfg!(test) {
        return (None, None);
    }
    match cli_tools_common::data_dir() {
        Ok(directory) => (Some(directory.join("cli-tools").join(PENDING_STATE_FILENAME)), None),
        Err(error) => (
            None,
            Some(format!(
                "Could not resolve data directory for pending setup state: {error:#}"
            )),
        ),
    }
}

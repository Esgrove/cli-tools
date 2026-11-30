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
    /// File path to persist updates to, or `None` when persistence is disabled.
    path: Option<PathBuf>,
    /// Pending setup records across servers.
    entries: Vec<PendingTorrentSetup>,
}

/// Remaining setup step required for an acknowledged filtered torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum PendingSetupStage {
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
        let path = resolve_store_path(explicit_path);
        let Some(ref file_path) = path else {
            return Self::default();
        };
        let entries = match std::fs::read_to_string(file_path) {
            Ok(content) => match serde_json::from_str::<Vec<PendingTorrentSetup>>(&content) {
                Ok(entries) => entries,
                Err(error) => {
                    cli_tools_common::print_yellow!(
                        "Could not parse pending qtorrent setup state at {}: {error}",
                        file_path.display()
                    );
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                cli_tools_common::print_yellow!(
                    "Could not read pending qtorrent setup state at {}: {error}",
                    file_path.display()
                );
                Vec::new()
            }
        };
        Self { path, entries }
    }

    /// Look up an unfinished setup record for `server` and `info_hash`.
    #[must_use]
    pub(super) fn get(&self, server: &str, info_hash: &str) -> Option<&PendingTorrentSetup> {
        self.entries
            .iter()
            .find(|entry| entry.server == server && entry.info_hash == info_hash)
    }

    /// Insert or replace a pending setup record and persist the store atomically.
    pub(super) fn upsert(&mut self, record: PendingTorrentSetup) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| entry.server == record.server && entry.info_hash == record.info_hash)
        {
            *existing = record;
        } else {
            self.entries.push(record);
        }
        self.save_best_effort();
    }

    /// Remove the pending setup record for `server` and `info_hash`, persisting if one was removed.
    pub(super) fn remove(&mut self, server: &str, info_hash: &str) {
        let before = self.entries.len();
        self.entries
            .retain(|entry| !(entry.server == server && entry.info_hash == info_hash));
        if self.entries.len() != before {
            self.save_best_effort();
        }
    }

    /// Persist the current records to disk, warning instead of failing if the file cannot be written.
    fn save_best_effort(&self) {
        if let Err(error) = self.save() {
            cli_tools_common::print_yellow!("Could not save pending qtorrent setup state: {error:#}");
        }
    }

    /// Atomically write the store to disk, removing the file when no pending entries remain.
    fn save(&self) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        if self.entries.is_empty() {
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
        let json = serde_json::to_string_pretty(&self.entries).context("Failed to serialize pending setup state")?;
        cli_tools_common::write_atomically(path, json)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        Ok(())
    }
}

/// Build the normalized `host:port` key identifying a qBittorrent server.
#[must_use]
pub(super) fn server_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim().to_ascii_lowercase())
}

/// Resolve the path of the pending-setup state file, respecting overrides and test isolation.
fn resolve_store_path(explicit_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit_path {
        return Some(path.to_path_buf());
    }
    if let Some(override_path) = std::env::var_os(PENDING_STATE_ENV) {
        return (!override_path.is_empty()).then(|| PathBuf::from(override_path));
    }
    if cfg!(test) {
        return None;
    }
    cli_tools_common::data_dir()
        .ok()
        .map(|directory| directory.join("cli-tools").join(PENDING_STATE_FILENAME))
}

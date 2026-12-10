//! qBittorrent `WebUI` API client module.
//!
//! Provides functions to interact with the qBittorrent `WebUI` API for authentication and adding torrents.
//!
//! Documentation:
//! <https://github.com/qbittorrent/qBittorrent/wiki/WebUI-API-(qBittorrent-5.0)>

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

/// Default timeout for qBittorrent `WebUI` HTTP requests.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// qBittorrent `WebUI` API client.
#[derive(Debug)]
pub struct QBittorrentClient {
    client: Client,
    base_url: String,
    authenticated: bool,
}

/// Parameters for adding a torrent to qBittorrent.
#[derive(Debug, Default)]
pub struct AddTorrentParams {
    /// Torrent file path.
    pub torrent_path: String,
    /// Torrent file bytes.
    pub torrent_bytes: Vec<u8>,
    /// Download folder path.
    pub save_path: Option<String>,
    /// Category for the torrent.
    pub category: Option<String>,
    /// Tags for the torrent (comma-separated).
    pub tags: Option<String>,
    /// Rename the torrent (sets the display name, not the actual file/folder name).
    pub rename: Option<String>,
    /// Skip hash checking.
    pub skip_checking: bool,
    /// Add torrent in paused state.
    pub paused: bool,
    /// Content layout: "Original", "Subfolder", or "`NoSubfolder`".
    /// Controls whether to create a subfolder for multi-file torrents.
    pub content_layout: Option<String>,
}

/// Error returned when qBittorrent definitively rejects adding a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRejectedError(String);

/// Torrents that qBittorrent reported as added.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AddedTorrents {
    /// IDs of the added torrents, empty when the server only answers "Ok.".
    ///
    /// The ID is the hash the API uses to address a torrent,
    /// which is the truncated v2 info hash for hybrid and v2 torrents.
    pub torrent_ids: Vec<String>,
}

/// Torrent info from the qBittorrent API `/torrents/info` endpoint.
#[derive(Debug, Deserialize)]
pub struct TorrentListItem {
    /// Torrent hash.
    pub hash: String,
    /// Torrent name.
    pub name: String,
    /// Time (Unix Epoch) when the torrent was added to the client.
    pub added_on: i64,
    /// Time (Unix Epoch) when the torrent completed, or `None` if not yet completed.
    #[serde(deserialize_with = "deserialize_completion_timestamp")]
    pub completion_on: Option<i64>,
    /// Torrent progress (percentage/100). Ranges from 0.0 to 1.0.
    pub progress: f64,
    /// Torrent share ratio. Max ratio value: 9999.
    pub ratio: f64,
    /// Path where this torrent's data is stored.
    pub save_path: String,
    /// Total size (bytes) of files selected for download.
    pub size: i64,
    /// Comma-concatenated tag list of the torrent.
    pub tags: String,
}

/// File info from the qBittorrent API `/torrents/files` endpoint.
#[derive(Debug, Deserialize)]
pub struct TorrentFileItem {
    /// File index.
    pub index: usize,
    /// File name (including relative path within the torrent).
    pub name: String,
    /// File priority (0 = do not download, 1 = normal, 6 = high, 7 = max).
    pub priority: u8,
}

/// JSON reply of `/torrents/add` in qBittorrent 5.2 and newer.
#[derive(Debug, Deserialize)]
struct AddTorrentReply {
    /// IDs of the torrents that were added.
    #[serde(default)]
    added_torrent_ids: Vec<String>,
    /// Number of torrents added.
    #[serde(default)]
    success_count: u64,
    /// Number of torrents still being added, such as magnet links waiting for metadata.
    #[serde(default)]
    pending_count: u64,
    /// Number of torrents that could not be added.
    #[serde(default)]
    failure_count: u64,
}

impl QBittorrentClient {
    /// Create a new qBittorrent client.
    ///
    /// # Panics
    /// Panics if the HTTP client cannot be built, which only happens when the TLS backend fails to initialize.
    #[must_use]
    pub fn new(host: &str, port: u16) -> Self {
        Self::try_new(host, port).expect("Failed to build HTTP client")
    }

    /// Create a new qBittorrent client.
    ///
    /// Supports bare hostnames, IPv4, IPv6, and full `http://`
    /// or `https://` base URLs with optional path prefixes.
    ///
    /// # Arguments
    /// * `host` - The host address or base URL (e.g., "localhost", "`::1`", or "<https://qbit.example.com/qbit>")
    /// * `port` - The `WebUI` port (default is usually 8080)
    ///
    /// # Errors
    /// Returns an error if the HTTP client cannot be built.
    pub fn try_new(host: &str, port: u16) -> Result<Self> {
        let base_url = build_base_url(host, port);
        let client = Client::builder()
            .cookie_store(true)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .build()
            .context("Failed to build HTTP client")?;

        Ok(Self {
            client,
            base_url,
            authenticated: false,
        })
    }

    /// Authenticate with the qBittorrent `WebUI`.
    ///
    /// # Errors
    /// Returns an error if authentication fails.
    pub async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let url = self.build_url("auth/login");

        let response = self
            .client
            .post(&url)
            .form(&[("username", username), ("password", password)])
            .send()
            .await
            .context("Failed to send login request")?;

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let trimmed = body.trim();

        if status == StatusCode::NO_CONTENT || (status == StatusCode::OK && trimmed == "Ok.") {
            self.authenticated = true;
            Ok(())
        } else if status == StatusCode::FORBIDDEN {
            bail!(
                "Authentication failed: HTTP {status}. The client IP may be banned after too many failed login attempts"
            )
        } else if status == StatusCode::UNAUTHORIZED {
            bail!("Authentication failed: HTTP {status}. Check credentials and WebUI host or origin validation")
        } else if trimmed == "Fails." {
            bail!("Authentication failed: Invalid username or password")
        } else {
            bail!("Authentication failed: HTTP {status} - {trimmed}")
        }
    }

    /// Log out from the qBittorrent `WebUI`.
    ///
    /// # Errors
    /// Returns an error if the logout request fails.
    pub async fn logout(&mut self) -> Result<()> {
        if !self.authenticated {
            return Ok(());
        }

        let url = self.build_url("auth/logout");

        self.client
            .post(&url)
            .send()
            .await
            .context("Failed to send logout request")?;

        self.authenticated = false;
        Ok(())
    }

    /// Add a torrent to qBittorrent and return the IDs the server reported for it.
    ///
    /// Older servers answer "Ok." without IDs, newer ones answer with JSON listing the added IDs.
    ///
    /// # Errors
    /// Returns an error if the torrent cannot be added, including when it may already be added.
    pub async fn add_torrent(&self, params: AddTorrentParams) -> Result<AddedTorrents> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url("torrents/add");

        // Extract filename from path
        let filename = Path::new(&params.torrent_path).file_name().map_or_else(
            || "torrent.torrent".to_string(),
            |name| name.to_string_lossy().to_string(),
        );

        // Build multipart form
        let torrent_part = Part::bytes(params.torrent_bytes)
            .file_name(filename)
            .mime_str("application/x-bittorrent")
            .context("Failed to set MIME type")?;

        let mut form = Form::new().part("torrents", torrent_part);

        // Add optional parameters
        if let Some(save_path) = params.save_path {
            form = form.text("savepath", save_path);
        }

        if let Some(category) = params.category {
            form = form.text("category", category);
        }

        if let Some(tags) = params.tags {
            form = form.text("tags", tags);
        }

        if let Some(rename) = params.rename {
            form = form.text("rename", rename);
        }

        if params.skip_checking {
            form = form.text("skip_checking", "true");
        }

        if params.paused {
            // Use both "paused" (legacy) and "stopped" (qBittorrent 5.0+) for compatibility
            form = form.text("paused", "true");
            form = form.text("stopped", "true");
        }

        if let Some(ref layout) = params.content_layout {
            form = form.text("contentLayout", layout.clone());
        }

        let response = self
            .client
            .post(&url)
            .multipart(form)
            .send()
            .await
            .context("Failed to send add torrent request")?;

        let status = response.status();

        match status {
            StatusCode::OK => {
                let body = response
                    .text()
                    .await
                    .context("Failed to read the add torrent acknowledgement")?;
                parse_add_reply(body.trim())
            }
            StatusCode::CONFLICT => Err(anyhow::Error::new(AddRejectedError(
                "qBittorrent rejected the torrent, it may already be added".to_owned(),
            ))),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => Err(anyhow::Error::new(AddRejectedError(
                "Torrent file is not valid".to_owned(),
            ))),
            StatusCode::FORBIDDEN => Err(anyhow::Error::new(AddRejectedError(
                "Authentication required or session expired".to_owned(),
            ))),
            _ => {
                let body = response
                    .text()
                    .await
                    .context("Failed to read add torrent error response")?;
                bail!("Failed to add torrent: HTTP {status} - {body}")
            }
        }
    }

    /// Start a stopped torrent, using the legacy resume endpoint if start is unavailable.
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn start_torrent(&self, info_hash: &str) -> Result<()> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let request = |endpoint| {
            self.client
                .post(self.build_url(endpoint))
                .form(&[("hashes", info_hash)])
        };
        let mut response = request("torrents/start")
            .send()
            .await
            .context("Failed to send start torrent request")?;
        if response.status() == StatusCode::NOT_FOUND {
            response = request("torrents/resume")
                .send()
                .await
                .context("Failed to send resume torrent request")?;
        }
        if response.status() != StatusCode::OK {
            bail!("Failed to start torrent: HTTP {}", response.status());
        }
        Ok(())
    }

    /// Get the API version from qBittorrent.
    ///
    /// # Errors
    /// Returns an error if the request fails or returns a non-OK HTTP status.
    pub async fn get_api_version(&self) -> Result<String> {
        let url = self.build_url("app/webapiVersion");

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to get API version")?;

        let status = response.status();
        let version = response.text().await.context("Failed to read API version")?;
        if status != StatusCode::OK {
            bail!("Failed to get API version: HTTP {status} - {}", version.trim());
        }
        Ok(version.trim().to_string())
    }

    /// Get the qBittorrent application version.
    ///
    /// # Errors
    /// Returns an error if the request fails or returns a non-OK HTTP status.
    pub async fn get_app_version(&self) -> Result<String> {
        let url = self.build_url("app/version");

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to get app version")?;

        let status = response.status();
        let version = response.text().await.context("Failed to read app version")?;
        if status != StatusCode::OK {
            bail!("Failed to get app version: HTTP {status} - {}", version.trim());
        }
        Ok(version.trim().to_string())
    }

    /// Set file priorities for a torrent.
    ///
    /// Priority values:
    /// - 0: Do not download
    /// - 1: Normal priority
    /// - 6: High priority
    /// - 7: Maximum priority
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn set_file_priorities(&self, info_hash: &str, file_indices: &[usize], priority: u8) -> Result<()> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        if file_indices.is_empty() {
            return Ok(());
        }

        let url = self.build_url("torrents/filePrio");

        // Format file indices as pipe-separated list
        let indices_str = file_indices
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("|");

        let response = self
            .client
            .post(&url)
            .form(&[
                ("hash", info_hash),
                ("id", &indices_str),
                ("priority", &priority.to_string()),
            ])
            .send()
            .await
            .context("Failed to send set file priorities request")?;

        let status = response.status();

        match status {
            StatusCode::OK => Ok(()),
            StatusCode::BAD_REQUEST => {
                bail!("Invalid priority value")
            }
            StatusCode::CONFLICT => {
                bail!("Torrent metadata has not yet been downloaded")
            }
            StatusCode::FORBIDDEN => {
                bail!("Authentication required or session expired")
            }
            StatusCode::NOT_FOUND => {
                bail!("Torrent hash not found")
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                bail!("Failed to set file priorities: HTTP {status} - {body}")
            }
        }
    }

    /// Get the list of all torrents in qBittorrent.
    ///
    /// Returns a map from torrent hash (lowercase) to `TorrentListItem`.
    /// The list is sorted by name.
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn get_torrent_list(&self) -> Result<HashMap<String, TorrentListItem>> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url("torrents/info?sort=name");

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to get torrent list")?;

        let status = response.status();

        if status == StatusCode::FORBIDDEN {
            bail!("Authentication required or session expired");
        }

        if status != StatusCode::OK {
            bail!("Failed to get torrent list: HTTP {status}");
        }

        let body = response.text().await.context("Failed to read torrent list response")?;

        let torrents: Vec<TorrentListItem> =
            serde_json::from_str(&body).context("Failed to parse torrent list JSON")?;

        let map = torrents
            .into_iter()
            .map(|item| {
                let hash = item.hash.to_lowercase();
                (hash, item)
            })
            .collect();

        Ok(map)
    }

    /// Rename a file within a torrent.
    ///
    /// This renames the actual file on disk, not just the display name.
    /// For single-file torrents, `old_path` is the original filename and `new_path` is the new filename.
    /// For multi-file torrents, paths are relative to the torrent's root folder.
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url("torrents/renameFile");

        let response = self
            .client
            .post(&url)
            .form(&[("hash", info_hash), ("oldPath", old_path), ("newPath", new_path)])
            .send()
            .await
            .context("Failed to send rename file request")?;

        let status = response.status();

        match status {
            StatusCode::OK => Ok(()),
            StatusCode::BAD_REQUEST => {
                bail!("Missing or invalid parameters for file rename")
            }
            StatusCode::CONFLICT => {
                bail!("Invalid new path or file name already in use")
            }
            StatusCode::FORBIDDEN => {
                bail!("Authentication required or session expired")
            }
            StatusCode::NOT_FOUND => {
                bail!("Torrent hash not found")
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                bail!("Failed to rename file: HTTP {status} - {body}")
            }
        }
    }

    /// Rename a folder within a torrent.
    ///
    /// This renames the actual folder on disk.
    /// For multi-file torrents, paths are relative to the save location.
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url("torrents/renameFolder");

        let response = self
            .client
            .post(&url)
            .form(&[("hash", info_hash), ("oldPath", old_path), ("newPath", new_path)])
            .send()
            .await
            .context("Failed to send rename folder request")?;

        let status = response.status();

        match status {
            StatusCode::OK => Ok(()),
            StatusCode::BAD_REQUEST => {
                bail!("Missing or invalid parameters for folder rename")
            }
            StatusCode::CONFLICT => {
                bail!("Invalid new path or folder name already in use")
            }
            StatusCode::FORBIDDEN => {
                bail!("Authentication required or session expired")
            }
            StatusCode::NOT_FOUND => {
                bail!("Torrent hash not found")
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                bail!("Failed to rename folder: HTTP {status} - {body}")
            }
        }
    }

    /// Set the name of a torrent (display name in qBittorrent).
    ///
    /// This changes the torrent's name as shown in the UI, not the actual file/folder name on disk.
    /// Use `rename_file` or `rename_folder` to change the actual content name.
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn set_torrent_name(&self, info_hash: &str, name: &str) -> Result<()> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url("torrents/rename");

        let response = self
            .client
            .post(&url)
            .form(&[("hash", info_hash), ("name", name)])
            .send()
            .await
            .context("Failed to send rename torrent request")?;

        let status = response.status();

        match status {
            StatusCode::OK => Ok(()),
            StatusCode::NOT_FOUND => {
                bail!("Torrent hash not found")
            }
            StatusCode::CONFLICT => {
                bail!("Torrent name is empty")
            }
            StatusCode::FORBIDDEN => {
                bail!("Authentication required or session expired")
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                bail!("Failed to rename torrent: HTTP {status} - {body}")
            }
        }
    }

    /// Get the file list for a specific torrent from qBittorrent.
    ///
    /// Returns the files with their current paths as qBittorrent sees them.
    /// This is useful to get the actual file paths after the torrent has been added,
    /// since the paths may differ from the torrent metadata (e.g. after folder renames).
    ///
    /// # Errors
    /// Returns an error if the request fails or if not authenticated.
    pub async fn get_torrent_files(&self, info_hash: &str) -> Result<Vec<TorrentFileItem>> {
        if !self.authenticated {
            bail!("Not authenticated. Call login() first.");
        }

        let url = self.build_url(&format!("torrents/files?hash={info_hash}"));

        let response = self
            .client
            .get(&url)
            .send()
            .await
            .context("Failed to get torrent files")?;

        let status = response.status();

        match status {
            StatusCode::OK => {
                let body = response.text().await.context("Failed to read torrent files response")?;
                let files: Vec<TorrentFileItem> =
                    serde_json::from_str(&body).context("Failed to parse torrent files JSON")?;

                Ok(files)
            }
            StatusCode::NOT_FOUND => {
                bail!("Torrent hash not found")
            }
            StatusCode::FORBIDDEN => {
                bail!("Authentication required or session expired")
            }
            _ => {
                let body = response.text().await.unwrap_or_default();
                bail!("Failed to get torrent files: HTTP {status} - {body}")
            }
        }
    }

    /// Build full API url from the base url and given endpoint.
    fn build_url(&self, url: &str) -> String {
        format!("{}/api/v2/{url}", self.base_url)
    }
}

impl fmt::Display for AddRejectedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AddRejectedError {}

impl TorrentListItem {
    /// Check if the torrent has completed downloading.
    ///
    /// A torrent is considered completed if its progress is 1.0 (100%)
    /// or if it has a valid completion timestamp.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        self.progress >= 1.0 || self.completion_on.is_some()
    }
}

/// Whether an error from [`QBittorrentClient::add_torrent`] represents a definite server rejection
/// rather than an ambiguous transport or gateway failure.
#[must_use]
pub fn is_definite_add_rejection(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AddRejectedError>().is_some()
}

/// Interpret the body of a successful `/torrents/add` reply.
fn parse_add_reply(body: &str) -> Result<AddedTorrents> {
    match body {
        "Ok." => return Ok(AddedTorrents::default()),
        "Fails." => {
            return Err(anyhow::Error::new(AddRejectedError(
                "qBittorrent rejected the torrent, it may already be added".to_owned(),
            )));
        }
        _ => {}
    }
    let Ok(reply) = serde_json::from_str::<AddTorrentReply>(body) else {
        bail!("qBittorrent did not acknowledge adding the torrent");
    };
    if reply.failure_count > 0 {
        return Err(anyhow::Error::new(AddRejectedError(
            "qBittorrent rejected the torrent, it may already be added".to_owned(),
        )));
    }
    if reply.success_count + reply.pending_count == 0 {
        bail!("qBittorrent did not acknowledge adding the torrent");
    }
    Ok(AddedTorrents {
        torrent_ids: reply.added_torrent_ids,
    })
}

/// Build the qBittorrent base URL from a host or URL string and port.
///
/// Accepts:
/// - Bare hostnames or IPv4 addresses (`localhost`, `192.168.1.10`) with optional `:port`
/// - Raw or bracketed IPv6 addresses (`::1`, `[::1]`, `[::1]:9090`)
/// - Full `http://` or `https://` URLs with optional port and path prefix (`https://qbit.example.com/qbit`)
fn build_base_url(host: &str, port: u16) -> String {
    let trimmed = host.trim().trim_end_matches('/');
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let (authority, path_suffix) = split_authority_and_path(rest);
        if has_explicit_port(authority) {
            format!("{scheme}://{authority}{path_suffix}")
        } else if is_bare_ipv6(authority) {
            format!("{scheme}://[{authority}]:{port}{path_suffix}")
        } else {
            format!("{scheme}://{authority}{path_suffix}")
        }
    } else {
        let (authority, path_suffix) = split_authority_and_path(trimmed);
        if has_explicit_port(authority) {
            format!("http://{authority}{path_suffix}")
        } else if is_bare_ipv6(authority) {
            format!("http://[{authority}]:{port}{path_suffix}")
        } else {
            format!("http://{authority}:{port}{path_suffix}")
        }
    }
}

/// Split a URL remainder into its authority and optional leading-slash path suffix.
fn split_authority_and_path(text: &str) -> (&str, String) {
    text.split_once('/').map_or((text, String::new()), |(authority, path)| {
        (authority, format!("/{path}"))
    })
}

/// Return whether `authority` already carries an explicit numeric `:port` suffix.
fn has_explicit_port(authority: &str) -> bool {
    if authority.starts_with('[') {
        authority
            .rsplit_once("]:")
            .is_some_and(|(_, port_str)| is_valid_port(port_str))
    } else {
        authority.split_once(':').is_some_and(|(host_part, port_str)| {
            !host_part.is_empty() && !port_str.contains(':') && is_valid_port(port_str)
        })
    }
}

/// Return whether `authority` is an unbracketed IPv6 literal (containing at least two colons).
fn is_bare_ipv6(authority: &str) -> bool {
    !authority.starts_with('[') && authority.matches(':').count() >= 2
}

/// Return whether `port_str` is a non-empty ASCII decimal port number.
fn is_valid_port(port_str: &str) -> bool {
    !port_str.is_empty() && port_str.bytes().all(|byte| byte.is_ascii_digit())
}

/// Deserialize a Unix timestamp into `Option<i64>`, treating negative values as `None`.
///
/// The qBittorrent API returns `-1` for `completion_on` when a torrent has not yet completed.
fn deserialize_completion_timestamp<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    if value < 0 { Ok(None) } else { Ok(Some(value)) }
}

#[cfg(test)]
mod test_torrent_list_item {
    use super::*;

    fn torrent(progress: f64, completion_on: Option<i64>) -> TorrentListItem {
        TorrentListItem {
            hash: "hash".to_string(),
            name: "name".to_string(),
            added_on: 1,
            completion_on,
            progress,
            ratio: 0.0,
            save_path: "/downloads".to_string(),
            size: 100,
            tags: String::new(),
        }
    }

    #[test]
    fn completion_uses_progress_or_timestamp() {
        assert!(torrent(1.0, None).is_completed());
        assert!(torrent(0.5, Some(10)).is_completed());
        assert!(!torrent(0.5, None).is_completed());
    }

    #[test]
    fn deserializes_completion_timestamp_sentinel() {
        let incomplete: TorrentListItem = serde_json::from_str(
            r#"{"hash":"a","name":"A","added_on":1,"completion_on":-1,"progress":0.0,"ratio":0.0,"save_path":"/a","size":10,"tags":""}"#,
        )
        .expect("incomplete torrent JSON should parse");
        let complete: TorrentListItem = serde_json::from_str(
            r#"{"hash":"b","name":"B","added_on":1,"completion_on":123,"progress":1.0,"ratio":1.0,"save_path":"/b","size":20,"tags":"tag"}"#,
        )
        .expect("completed torrent JSON should parse");

        assert_eq!(incomplete.completion_on, None);
        assert_eq!(complete.completion_on, Some(123));
    }

    #[test]
    fn rejects_invalid_field_types() {
        let result = serde_json::from_str::<TorrentListItem>(
            r#"{"hash":"a","name":"A","added_on":1,"completion_on":"never","progress":0.0,"ratio":0.0,"save_path":"/a","size":10,"tags":""}"#,
        );
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod test_client_without_network {
    use super::*;

    #[test]
    fn constructs_expected_base_url_and_api_urls() {
        let client = QBittorrentClient::new("localhost", 8080);
        assert!(!client.authenticated);
        assert_eq!(client.base_url, "http://localhost:8080");
        assert_eq!(
            client.build_url("auth/login"),
            "http://localhost:8080/api/v2/auth/login"
        );
        assert_eq!(
            build_base_url("https://qbit.example.com/qbit/", 8080),
            "https://qbit.example.com/qbit"
        );
        assert_eq!(
            build_base_url("https://qbit.example.com:8443/sub/", 8080),
            "https://qbit.example.com:8443/sub"
        );
        assert_eq!(build_base_url("::1", 8080), "http://[::1]:8080");
        assert_eq!(build_base_url("[::1]", 8080), "http://[::1]:8080");
        assert_eq!(build_base_url("127.0.0.1:9090", 8080), "http://127.0.0.1:9090");
        assert_eq!(build_base_url("[::1]:9090", 8080), "http://[::1]:9090");
        assert_eq!(build_base_url("http://::1", 8080), "http://[::1]:8080");
        assert_eq!(build_base_url("http://::1/sub/", 8080), "http://[::1]:8080/sub");
        assert_eq!(build_base_url("http://[::1]:9090", 8080), "http://[::1]:9090");
        assert_eq!(
            build_base_url("http://127.0.0.1:9090/sub", 8080),
            "http://127.0.0.1:9090/sub"
        );
        assert_eq!(build_base_url("fe80::1", 8080), "http://[fe80::1]:8080");
        assert_eq!(build_base_url("localhost:9090", 8080), "http://localhost:9090");
    }

    #[tokio::test]
    async fn logout_is_noop_when_unauthenticated() -> anyhow::Result<()> {
        let mut client = QBittorrentClient::new("localhost", 8080);
        client.logout().await?;
        assert!(!client.authenticated);
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_operations_fail_before_network_when_unauthenticated() {
        let client = QBittorrentClient::new("localhost", 8080);
        let add_error = client
            .add_torrent(AddTorrentParams::default())
            .await
            .expect_err("adding without login should fail");
        let priority_error = client
            .set_file_priorities("hash", &[0], 1)
            .await
            .expect_err("setting priorities without login should fail");
        let list_error = client
            .get_torrent_list()
            .await
            .expect_err("listing without login should fail");

        assert!(add_error.to_string().contains("Not authenticated"));
        assert!(priority_error.to_string().contains("Not authenticated"));
        assert!(list_error.to_string().contains("Not authenticated"));
    }
}

#[cfg(test)]
mod test_client_with_local_server {
    use super::*;
    use crate::test_server::{Route, route, serve};

    /// Client pointed at a local server with the given routes.
    async fn client_for(routes: Vec<Route>) -> QBittorrentClient {
        QBittorrentClient::new("127.0.0.1", serve(routes).await)
    }

    /// Client that skips the login request, for testing one endpoint at a time.
    async fn authenticated_client_for(routes: Vec<Route>) -> QBittorrentClient {
        let mut client = client_for(routes).await;
        client.authenticated = true;
        client
    }

    const TORRENT_LIST: &str = r#"[
        {"hash":"ABC","name":"First","added_on":1,"completion_on":-1,"progress":0.5,"ratio":0.0,"save_path":"/a","size":10,"tags":""},
        {"hash":"def","name":"Second","added_on":2,"completion_on":3,"progress":1.0,"ratio":1.5,"save_path":"/b","size":20,"tags":"tag"}
    ]"#;

    const TORRENT_FILES: &str =
        r#"[{"index":0,"name":"Folder/one.mkv","priority":1},{"index":1,"name":"Folder/two.nfo","priority":0}]"#;

    #[tokio::test]
    async fn successful_session_covers_every_endpoint() -> anyhow::Result<()> {
        let mut client = client_for(vec![
            route("/api/v2/auth/login", 200, "Ok."),
            route("/api/v2/auth/logout", 200, ""),
            route("/api/v2/app/version", 200, "v5.0.0"),
            route("/api/v2/app/webapiVersion", 200, "2.11.2"),
            route("/api/v2/torrents/add", 200, "Ok."),
            route("/api/v2/torrents/info", 200, TORRENT_LIST),
            route("/api/v2/torrents/files", 200, TORRENT_FILES),
            route("/api/v2/torrents/filePrio", 200, ""),
            route("/api/v2/torrents/renameFile", 200, ""),
            route("/api/v2/torrents/renameFolder", 200, ""),
            route("/api/v2/torrents/rename", 200, ""),
        ])
        .await;

        client.login("user", "password").await?;
        assert!(client.authenticated);
        assert_eq!(client.get_app_version().await?, "v5.0.0");
        assert_eq!(client.get_api_version().await?, "2.11.2");

        client
            .add_torrent(AddTorrentParams {
                torrent_path: "downloads/example.torrent".to_string(),
                torrent_bytes: b"d4:infod4:name7:exampleee".to_vec(),
                save_path: Some("/downloads".to_string()),
                category: Some("movies".to_string()),
                tags: Some("new".to_string()),
                rename: Some("Example".to_string()),
                skip_checking: true,
                paused: true,
                content_layout: Some("Original".to_string()),
            })
            .await?;

        let torrents = client.get_torrent_list().await?;
        assert_eq!(torrents.len(), 2);
        assert_eq!(torrents["abc"].name, "First");
        assert!(!torrents["abc"].is_completed());
        assert!(torrents["def"].is_completed());

        let files = client.get_torrent_files("abc").await?;
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].name, "Folder/two.nfo");
        assert_eq!(files[1].priority, 0);

        client.set_file_priorities("abc", &[1], 0).await?;
        client.set_file_priorities("abc", &[], 0).await?;
        client.rename_file("abc", "Folder/one.mkv", "Folder/One.mkv").await?;
        client.rename_folder("abc", "Folder", "New Folder").await?;
        client.set_torrent_name("abc", "New Name").await?;

        client.logout().await?;
        assert!(!client.authenticated);
        Ok(())
    }

    #[tokio::test]
    async fn a_truncated_add_reply_is_an_error() {
        let client = authenticated_client_for(vec![route("/api/v2/torrents/add", 200, "Ok.").truncated()]).await;
        let result = client.add_torrent(AddTorrentParams::default()).await;
        assert!(result.is_err(), "an unreadable response body is not an acknowledgement");
    }

    #[tokio::test]
    async fn an_add_rejected_with_fails_is_an_error() {
        let client = authenticated_client_for(vec![route("/api/v2/torrents/add", 200, "Fails.")]).await;

        let result = client
            .add_torrent(AddTorrentParams {
                torrent_path: "downloads/example.torrent".to_string(),
                torrent_bytes: b"d4:infod4:name7:exampleee".to_vec(),
                save_path: None,
                category: None,
                tags: None,
                rename: None,
                skip_checking: false,
                paused: false,
                content_layout: None,
            })
            .await;

        let error = result.expect_err("a rejected torrent should not count as added");
        assert!(error.to_string().contains("rejected"), "{error}");
    }

    #[tokio::test]
    async fn an_add_acknowledged_with_json_returns_the_added_torrent_ids() -> anyhow::Result<()> {
        // The reply of qBittorrent 5.3 with Web API 2.16 for one added torrent.
        let body = r#"{"added_torrent_ids":["670c465e90ad9ac861938287baec6a7bdee5b392"],"failure_count":0,"pending_count":0,"success_count":1}"#;
        let client = authenticated_client_for(vec![route("/api/v2/torrents/add", 200, body)]).await;

        let added = client.add_torrent(AddTorrentParams::default()).await?;

        assert_eq!(added.torrent_ids, ["670c465e90ad9ac861938287baec6a7bdee5b392"]);
        Ok(())
    }

    #[tokio::test]
    async fn an_add_acknowledged_with_ok_returns_no_ids() -> anyhow::Result<()> {
        let client = authenticated_client_for(vec![route("/api/v2/torrents/add", 200, "Ok.")]).await;

        let added = client.add_torrent(AddTorrentParams::default()).await?;

        assert_eq!(added.torrent_ids, Vec::<String>::new());
        Ok(())
    }

    #[tokio::test]
    async fn an_add_that_failed_or_conflicts_reports_that_it_may_already_be_added() {
        let json_failure = r#"{"added_torrent_ids":[],"failure_count":1,"pending_count":0,"success_count":0}"#;
        for (status, body) in [(200, json_failure), (409, "Conflict")] {
            let client = authenticated_client_for(vec![route("/api/v2/torrents/add", status, body)]).await;

            let error = client
                .add_torrent(AddTorrentParams::default())
                .await
                .expect_err("a rejected torrent should not count as added");

            assert!(error.to_string().contains("may already be added"), "{status}: {error}");
        }
    }

    #[tokio::test]
    async fn login_accepts_no_content_and_allows_api_requests() -> anyhow::Result<()> {
        let mut client = client_for(vec![
            route("/api/v2/auth/login", 204, ""),
            route("/api/v2/torrents/info", 200, TORRENT_LIST),
        ])
        .await;

        client.login("user", "password").await?;
        assert!(client.authenticated);
        assert_eq!(client.get_torrent_list().await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn login_reports_wrong_credentials_and_unexpected_replies() {
        let mut rejected = client_for(vec![route("/api/v2/auth/login", 200, "Fails.")]).await;
        let mut unauthorized = client_for(vec![route("/api/v2/auth/login", 401, "")]).await;
        let mut forbidden = client_for(vec![route("/api/v2/auth/login", 403, "")]).await;
        let mut broken = client_for(vec![route("/api/v2/auth/login", 500, "boom")]).await;

        let rejected_error = rejected.login("user", "wrong").await.expect_err("should fail");
        let unauthorized_error = unauthorized.login("user", "wrong").await.expect_err("should fail");
        let forbidden_error = forbidden.login("user", "wrong").await.expect_err("should fail");
        let broken_error = broken.login("user", "password").await.expect_err("should fail");

        assert!(rejected_error.to_string().contains("Invalid username or password"));
        assert!(unauthorized_error.to_string().contains("HTTP 401"));
        assert!(forbidden_error.to_string().contains("HTTP 403"));
        assert!(broken_error.to_string().contains("HTTP 500"), "{broken_error}");
        assert!(!rejected.authenticated);
    }

    #[tokio::test]
    async fn add_torrent_maps_error_statuses() {
        let invalid = authenticated_client_for(vec![route("/api/v2/torrents/add", 415, "")]).await;
        let expired = authenticated_client_for(vec![route("/api/v2/torrents/add", 403, "")]).await;
        let other = authenticated_client_for(vec![route("/api/v2/torrents/add", 500, "broken")]).await;

        let invalid_error = invalid
            .add_torrent(AddTorrentParams::default())
            .await
            .expect_err("should fail");
        let expired_error = expired
            .add_torrent(AddTorrentParams::default())
            .await
            .expect_err("should fail");
        let other_error = other
            .add_torrent(AddTorrentParams::default())
            .await
            .expect_err("should fail");

        assert!(invalid_error.to_string().contains("not valid"));
        assert!(expired_error.to_string().contains("session expired"));
        assert!(other_error.to_string().contains("HTTP 500"), "{other_error}");
    }

    #[tokio::test]
    async fn file_priorities_map_error_statuses() {
        for (status, expected) in [
            (400, "Invalid priority"),
            (409, "metadata has not yet been downloaded"),
            (403, "session expired"),
            (404, "hash not found"),
            (500, "HTTP 500"),
        ] {
            let client = authenticated_client_for(vec![route("/api/v2/torrents/filePrio", status, "")]).await;

            let error = client
                .set_file_priorities("abc", &[0, 2], 0)
                .await
                .expect_err("should fail");

            assert!(error.to_string().contains(expected), "{status}: {error}");
        }
    }

    #[tokio::test]
    async fn renames_map_error_statuses() {
        for (status, expected) in [
            (400, "Missing or invalid parameters"),
            (409, "already in use"),
            (403, "session expired"),
            (404, "hash not found"),
            (500, "HTTP 500"),
        ] {
            let client = authenticated_client_for(vec![
                route("/api/v2/torrents/renameFile", status, ""),
                route("/api/v2/torrents/renameFolder", status, ""),
            ])
            .await;

            let file_error = client.rename_file("abc", "old", "new").await.expect_err("should fail");
            let folder_error = client
                .rename_folder("abc", "old", "new")
                .await
                .expect_err("should fail");

            assert!(file_error.to_string().contains(expected), "{status}: {file_error}");
            assert!(folder_error.to_string().contains(expected), "{status}: {folder_error}");
        }
    }

    #[tokio::test]
    async fn torrent_name_maps_error_statuses() {
        for (status, expected) in [
            (404, "hash not found"),
            (409, "name is empty"),
            (403, "session expired"),
            (500, "HTTP 500"),
        ] {
            let client = authenticated_client_for(vec![route("/api/v2/torrents/rename", status, "")]).await;

            let error = client.set_torrent_name("abc", "name").await.expect_err("should fail");

            assert!(error.to_string().contains(expected), "{status}: {error}");
        }
    }

    #[tokio::test]
    async fn torrent_files_and_list_map_error_statuses_and_bad_json() {
        let missing = authenticated_client_for(vec![route("/api/v2/torrents/files", 404, "")]).await;
        let expired = authenticated_client_for(vec![
            route("/api/v2/torrents/files", 403, ""),
            route("/api/v2/torrents/info", 403, ""),
        ])
        .await;
        let broken = authenticated_client_for(vec![
            route("/api/v2/torrents/files", 500, "broken"),
            route("/api/v2/torrents/info", 200, "not json"),
        ])
        .await;
        let unauthenticated = client_for(Vec::new()).await;

        assert!(
            missing
                .get_torrent_files("abc")
                .await
                .expect_err("should fail")
                .to_string()
                .contains("hash not found")
        );
        assert!(
            expired
                .get_torrent_files("abc")
                .await
                .expect_err("should fail")
                .to_string()
                .contains("session expired")
        );
        assert!(
            expired
                .get_torrent_list()
                .await
                .expect_err("should fail")
                .to_string()
                .contains("session expired")
        );
        assert!(
            broken
                .get_torrent_files("abc")
                .await
                .expect_err("should fail")
                .to_string()
                .contains("HTTP 500")
        );
        assert!(
            broken
                .get_torrent_list()
                .await
                .expect_err("should fail")
                .to_string()
                .contains("JSON")
        );
        assert!(
            unauthenticated
                .get_torrent_files("abc")
                .await
                .expect_err("should fail")
                .to_string()
                .contains("Not authenticated")
        );
    }
}

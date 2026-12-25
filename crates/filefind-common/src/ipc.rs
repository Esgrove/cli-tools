//! Inter-process communication for daemon control, status, and in-memory index queries.
//!
//! This module provides a framed IPC mechanism using named pipes (Windows) or Unix domain sockets
//! (other platforms) for communication between the daemon and client applications (CLI, tray app).
//!
//! Messages use postcard binary serialization framed with a 4-byte big-endian length prefix.

#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::{Read, Write};
#[cfg(not(windows))]
use std::os::unix::net::UnixStream;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
#[cfg(windows)]
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::database::{DatabaseStats, DuplicateOptions, VolumeStats};
use crate::types::{FileEntry, IndexedVolume};
pub use crate::web_query::SearchMode;
use crate::web_query::{
    AnalyticsQuery, DirectoryListQuery, DirectoryListing, IndexAnalytics, WebSearchFilter, WebSearchPage,
};

/// Environment variable naming an explicit IPC socket/pipe path.
pub const IPC_SOCKET_ENV: &str = "FILEFIND_IPC_PATH";

/// Default timeout for control IPC operations.
pub const IPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Default timeout for index query IPC operations that may return large result sets.
pub const IPC_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Name of the named pipe (Windows) or socket file (Unix).
pub const IPC_PIPE_NAME: &str = "filefind-daemon";

/// Maximum incoming request payload size in bytes (64 KiB).
pub const MAX_REQUEST_SIZE: usize = 64 * 1024;

/// Maximum response payload size in bytes (64 MiB).
pub const MAX_RESPONSE_SIZE: usize = 64 * 1024 * 1024;

/// Windows `ERROR_PIPE_BUSY` status code returned when all named pipe instances are temporarily busy.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// Maximum wait interval for a single `WaitNamedPipeW` call during pipe busy retries.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
const PIPE_BUSY_MAX_WAIT: Duration = Duration::from_millis(250);

/// Fallback delay between retries when `WaitNamedPipeW` returns without a ready pipe instance.
#[cfg(windows)]
const PIPE_BUSY_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Path to the IPC socket/pipe.
static IPC_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    if let Some(override_path) = std::env::var_os(IPC_SOCKET_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(override_path);
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\{IPC_PIPE_NAME}"))
    }
    #[cfg(not(windows))]
    {
        default_unix_socket_path()
    }
});

/// Current daemon status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// Current state of the daemon.
    pub state: DaemonStateInfo,
    /// Number of indexed files.
    pub indexed_files: u64,
    /// Number of indexed directories.
    pub indexed_directories: u64,
    /// Number of monitored volumes.
    pub monitored_volumes: u32,
    /// Uptime in seconds.
    pub uptime_seconds: u64,
    /// Whether indexing is currently paused.
    pub is_paused: bool,
    /// Monotonic mutation counter of the daemon's in-memory index.
    pub index_generation: u64,
    /// Number of queued external path changes awaiting drain.
    pub pending_changes: usize,
}

/// Parameters for an index search executed by the daemon against its in-memory index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    /// Patterns to match.
    pub patterns: Vec<String>,
    /// Pattern matching mode.
    pub mode: SearchMode,
    /// Whether all patterns must match (logical AND).
    /// When false, any pattern matches (logical OR).
    pub match_all: bool,
    /// Whether matching is case-sensitive.
    pub case_sensitive: bool,
    /// Maximum number of entries to return (`usize::MAX` for unlimited).
    pub limit: usize,
}

/// Parameters for a duplicate file lookup executed by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicatesQuery {
    /// Optional drive prefixes to restrict results to (empty means all volumes).
    pub drives: Vec<String>,
    /// Optional maximum number of duplicate groups to return.
    pub limit: Option<usize>,
    /// The key duplicate files share and the smallest file size considered.
    pub options: DuplicateOptions,
}

/// One group of duplicate files sharing the same duplicate key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    /// Key shared by all files in `files`, the lowercase stem unless the query chose another key.
    pub stem: String,
    /// Files sharing `stem`.
    pub files: Vec<FileEntry>,
}

/// Per-volume index statistics paired with its volume ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStatsEntry {
    /// Volume ID in the index.
    pub volume_id: i64,
    /// File, directory, and size totals for the volume.
    pub stats: VolumeStats,
}

/// IPC client for communicating with the daemon.
pub struct IpcClient {
    /// Timeout for operations.
    timeout: Duration,
    /// Custom pipe/socket path. When `None`, uses the default path.
    pipe_path: Option<PathBuf>,
}

/// Commands that can be sent to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonCommand {
    /// Request daemon to stop.
    Stop,
    /// Request current status.
    GetStatus,
    /// Request daemon to perform a rescan.
    Rescan,
    /// Pause indexing.
    Pause,
    /// Resume indexing.
    Resume,
    /// Ping to check if daemon is alive.
    Ping,
    /// Prune database entries for files/directories that no longer exist.
    Prune,
    /// Search the daemon's in-memory index.
    Search(SearchQuery),
    /// Find duplicate files grouped by case-insensitive stem.
    FindDuplicates(DuplicatesQuery),
    /// Request aggregate index statistics (files, directories, volumes, total size).
    GetIndexStats,
    /// Request all indexed volumes.
    GetVolumes,
    /// Request per-volume file count, directory count, and total size.
    GetVolumeStats {
        /// Volume ID to inspect, or `None` to return stats for all volumes.
        volume_id: Option<i64>,
    },
    /// Request the current monotonic mutation generation of the in-memory index.
    GetIndexGeneration,
    /// Execute a filtered, sorted, paginated web search against the in-memory index.
    WebSearch(WebSearchFilter),
    /// Compute or fetch cached single-pass analytics over the in-memory index.
    GetAnalytics(AnalyticsQuery),
    /// List one directory level with rolled-up recursive sizes.
    ListDirectory(DirectoryListQuery),
    /// Drain any queued external path changes immediately into the database and memory index.
    DrainPendingQueue,
    /// Look up one entry by exact stored full path in the daemon's in-memory index.
    GetFileByPath(String),
}

/// Response from the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonResponse {
    /// Acknowledgement of command.
    Ok,
    /// Error response with message.
    Error(String),
    /// Status information.
    Status(DaemonStatus),
    /// Pong response to ping.
    Pong,
    /// Matching file entries from a [`DaemonCommand::Search`] request.
    SearchResults(Vec<FileEntry>),
    /// Duplicate file groups from a [`DaemonCommand::FindDuplicates`] request.
    DuplicateGroups(Vec<DuplicateGroup>),
    /// Aggregate index statistics from a [`DaemonCommand::GetIndexStats`] request.
    IndexStats(DatabaseStats),
    /// All indexed volumes from a [`DaemonCommand::GetVolumes`] request.
    Volumes(Vec<IndexedVolume>),
    /// Per-volume statistics from a [`DaemonCommand::GetVolumeStats`] request.
    VolumeStats(Vec<VolumeStatsEntry>),
    /// Current monotonic in-memory index generation from [`DaemonCommand::GetIndexGeneration`].
    IndexGeneration(u64),
    /// Filtered, paginated search page from [`DaemonCommand::WebSearch`].
    WebSearchResults(WebSearchPage),
    /// Single-pass index analytics snapshot from [`DaemonCommand::GetAnalytics`].
    Analytics(Box<IndexAnalytics>),
    /// Directory drill-down listing from [`DaemonCommand::ListDirectory`].
    DirectoryListing(DirectoryListing),
    /// Exact stored-path entry lookup result from [`DaemonCommand::GetFileByPath`].
    FileEntry(Option<FileEntry>),
}

/// Simplified daemon state for IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonStateInfo {
    /// Daemon is stopped.
    Stopped,
    /// Daemon is starting up.
    Starting,
    /// Daemon is running normally.
    Running,
    /// Daemon is currently scanning.
    Scanning,
    /// Daemon is stopping.
    Stopping,
}

impl Default for DaemonStatus {
    fn default() -> Self {
        Self {
            state: DaemonStateInfo::Stopped,
            indexed_files: 0,
            indexed_directories: 0,
            monitored_volumes: 0,
            uptime_seconds: 0,
            is_paused: false,
            index_generation: 0,
            pending_changes: 0,
        }
    }
}

impl IpcClient {
    /// Create a new IPC client with default timeout.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            timeout: IPC_TIMEOUT,
            pipe_path: None,
        }
    }

    /// Create a new IPC client with custom timeout.
    #[must_use]
    pub const fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            pipe_path: None,
        }
    }

    /// Set a custom pipe/socket path for this client.
    ///
    /// This is primarily used for integration testing with isolated pipe names.
    /// When not set, the default global IPC path is used.
    #[must_use]
    pub fn with_pipe_path(mut self, path: PathBuf) -> Self {
        self.pipe_path = Some(path);
        self
    }

    /// Check if the daemon is running.
    #[must_use]
    pub fn is_daemon_running(&self) -> bool {
        self.send_command(DaemonCommand::Ping).is_ok()
    }

    /// Send a command to the daemon and receive a response.
    ///
    /// Takes `command` by value so Windows can move it into the timed pipe worker thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection to the daemon fails or if the response cannot be parsed.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Windows moves command into a worker thread while Unix borrows it"
    )]
    pub fn send_command(&self, command: DaemonCommand) -> Result<DaemonResponse> {
        #[cfg(windows)]
        {
            self.send_command_windows(command)
        }
        #[cfg(not(windows))]
        {
            self.send_command_unix(&command)
        }
    }

    /// Get the current daemon status.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_status(&self) -> Result<DaemonStatus> {
        match self.send_command(DaemonCommand::GetStatus)? {
            DaemonResponse::Status(status) => Ok(status),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request the daemon to stop.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon cannot be stopped.
    pub fn stop_daemon(&self) -> Result<()> {
        match self.send_command(DaemonCommand::Stop)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to stop daemon: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request the daemon to rescan.
    ///
    /// # Errors
    ///
    /// Returns an error if the rescan cannot be triggered.
    pub fn rescan(&self) -> Result<()> {
        match self.send_command(DaemonCommand::Rescan)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to trigger rescan: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Pause indexing.
    ///
    /// # Errors
    ///
    /// Returns an error if indexing cannot be paused.
    pub fn pause(&self) -> Result<()> {
        match self.send_command(DaemonCommand::Pause)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to pause: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Resume indexing.
    ///
    /// # Errors
    ///
    /// Returns an error if indexing cannot be resumed.
    pub fn resume(&self) -> Result<()> {
        match self.send_command(DaemonCommand::Resume)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to resume: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Prune database entries for files/directories that no longer exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the prune cannot be triggered.
    pub fn prune(&self) -> Result<()> {
        match self.send_command(DaemonCommand::Prune)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to trigger prune: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Execute an index search against the daemon's in-memory index.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails or the query is rejected.
    pub fn search(&self, query: SearchQuery) -> Result<Vec<FileEntry>> {
        match self.send_command(DaemonCommand::Search(query))? {
            DaemonResponse::SearchResults(entries) => Ok(entries),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon search error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Find duplicate files through the daemon's in-memory index.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails or the daemon returns an error.
    pub fn find_duplicates(&self, query: DuplicatesQuery) -> Result<Vec<DuplicateGroup>> {
        match self.send_command(DaemonCommand::FindDuplicates(query))? {
            DaemonResponse::DuplicateGroups(groups) => Ok(groups),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon duplicates error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request aggregate index statistics from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_index_stats(&self) -> Result<DatabaseStats> {
        match self.send_command(DaemonCommand::GetIndexStats)? {
            DaemonResponse::IndexStats(stats) => Ok(stats),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request all indexed volumes from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_volumes(&self) -> Result<Vec<IndexedVolume>> {
        match self.send_command(DaemonCommand::GetVolumes)? {
            DaemonResponse::Volumes(volumes) => Ok(volumes),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request per-volume statistics from the daemon.
    ///
    /// Pass `None` to fetch statistics for every indexed volume in a single round-trip.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_volume_stats(&self, volume_id: Option<i64>) -> Result<Vec<VolumeStatsEntry>> {
        match self.send_command(DaemonCommand::GetVolumeStats { volume_id })? {
            DaemonResponse::VolumeStats(entries) => Ok(entries),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request the current monotonic mutation generation of the daemon's in-memory index.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_index_generation(&self) -> Result<u64> {
        match self.send_command(DaemonCommand::GetIndexGeneration)? {
            DaemonResponse::IndexGeneration(generation) => Ok(generation),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Execute a filtered, sorted, paginated web search against the daemon's in-memory index.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails or the query is rejected.
    pub fn web_search(&self, filter: WebSearchFilter) -> Result<WebSearchPage> {
        match self.send_command(DaemonCommand::WebSearch(filter))? {
            DaemonResponse::WebSearchResults(page) => Ok(page),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon web search error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request pre-aggregated index analytics from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn get_analytics(&self, query: AnalyticsQuery) -> Result<IndexAnalytics> {
        match self.send_command(DaemonCommand::GetAnalytics(query))? {
            DaemonResponse::Analytics(analytics) => Ok(*analytics),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon analytics error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Request a directory drill-down listing with rolled-up recursive sizes from the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn list_directory(&self, query: DirectoryListQuery) -> Result<DirectoryListing> {
        match self.send_command(DaemonCommand::ListDirectory(query))? {
            DaemonResponse::DirectoryListing(listing) => Ok(listing),
            DaemonResponse::Error(error) => anyhow::bail!("Daemon directory listing error: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Ask the daemon to drain any queued external path changes immediately.
    ///
    /// # Errors
    ///
    /// Returns an error if communication with the daemon fails.
    pub fn drain_pending_queue(&self) -> Result<()> {
        match self.send_command(DaemonCommand::DrainPendingQueue)? {
            DaemonResponse::Ok => Ok(()),
            DaemonResponse::Error(error) => anyhow::bail!("Failed to drain pending queue: {error}"),
            other => anyhow::bail!("Unexpected response: {other:?}"),
        }
    }

    /// Look up an exact stored full path in the daemon's in-memory index.
    ///
    /// Fails closed if the daemon does not support exact path lookup or reports an error.
    ///
    /// # Errors
    /// Returns an error if the IPC request fails or the daemon rejects the command.
    pub fn get_file_by_path(&self, full_path: &str) -> Result<Option<FileEntry>> {
        match self.send_command(DaemonCommand::GetFileByPath(full_path.to_string()))? {
            DaemonResponse::FileEntry(entry) => Ok(entry),
            DaemonResponse::Error(error) => anyhow::bail!("Exact path lookup failed: {error}"),
            other => anyhow::bail!("Unexpected response to GetFileByPath: {other:?}"),
        }
    }

    /// Get the effective pipe/socket path for this client.
    fn pipe_path(&self) -> &Path {
        self.pipe_path.as_deref().unwrap_or_else(|| get_ipc_path())
    }

    /// Send a framed IPC command over a Windows named pipe with timeout and cancellation support.
    #[cfg(windows)]
    fn send_command_windows(&self, command: DaemonCommand) -> Result<DaemonResponse> {
        const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

        let pipe_path = self.pipe_path();
        let max_connect_wait = self.timeout.min(IPC_TIMEOUT);

        // Retry transiently busy pipe instances during server turnover.
        let pipe = open_with_pipe_busy_retry(
            max_connect_wait,
            || {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(FILE_FLAG_OVERLAPPED)
                    .open(pipe_path)
            },
            |wait_duration| wait_for_named_pipe(pipe_path, wait_duration),
        )
        .context("Failed to connect to daemon - is it running?")?;

        // Named pipes have no read or write timeouts, so the exchange runs on a worker thread.
        // When the daemon does not answer in time, its pending I/O is cancelled and the worker returns.
        let pipe = Arc::new(pipe);
        let worker_pipe = Arc::clone(&pipe);
        let (sender, receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut stream = &*worker_pipe;
            let result = command
                .write_to(&mut stream)
                .and_then(|()| stream.flush().context("Failed to flush IPC command"))
                .and_then(|()| DaemonResponse::read_from(&mut stream));
            let _ = sender.send(result);
        });

        if let Ok(result) = receiver.recv_timeout(self.timeout) {
            let _ = worker.join();
            return result;
        }
        cancel_pipe_io(&pipe);
        let _ = worker.join();
        anyhow::bail!("IPC operation timed out after {:?}", self.timeout)
    }

    /// Send a framed IPC command over a Unix domain socket with read and write timeouts.
    #[cfg(not(windows))]
    fn send_command_unix(&self, command: &DaemonCommand) -> Result<DaemonResponse> {
        let socket_path = self.pipe_path();

        let mut stream = UnixStream::connect(socket_path).context("Failed to connect to daemon - is it running?")?;

        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;

        command.write_to(&mut stream)?;

        DaemonResponse::read_from(&mut stream)
    }
}

impl Default for IpcClient {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonCommand {
    /// Read and deserialize a command from a reader, enforcing [`MAX_REQUEST_SIZE`].
    ///
    /// # Errors
    ///
    /// Returns an error if reading fails, the frame exceeds [`MAX_REQUEST_SIZE`], or deserialization fails.
    pub fn read_from<R: Read>(reader: &mut R) -> Result<Self> {
        let data = read_message_with_limit(reader, MAX_REQUEST_SIZE)?;
        Self::deserialize(&data)
    }

    /// Deserialize a command from bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if deserialization fails.
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        postcard::from_bytes(bytes).context("Failed to deserialize command")
    }

    /// Serialize this command to bytes for transmission.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        postcard::to_stdvec(self).context("Failed to serialize command")
    }

    /// Serialize and write this command to a writer with length framing.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails, the payload exceeds [`MAX_REQUEST_SIZE`], or writing fails.
    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<()> {
        let data = self.serialize()?;
        if data.len() > MAX_REQUEST_SIZE {
            anyhow::bail!("Command too large: {} bytes (max {MAX_REQUEST_SIZE})", data.len());
        }
        write_message(writer, &data)
    }
}

impl DaemonResponse {
    /// Read and deserialize a response from a reader, enforcing [`MAX_RESPONSE_SIZE`].
    ///
    /// # Errors
    ///
    /// Returns an error if reading fails, the frame exceeds [`MAX_RESPONSE_SIZE`], or deserialization fails.
    pub fn read_from<R: Read>(reader: &mut R) -> Result<Self> {
        let data = read_message_with_limit(reader, MAX_RESPONSE_SIZE)?;
        Self::deserialize(&data)
    }

    /// Deserialize a response from bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if deserialization fails.
    pub fn deserialize(bytes: &[u8]) -> Result<Self> {
        postcard::from_bytes(bytes).context("Failed to deserialize response")
    }

    /// Serialize and write this response to a writer with length framing.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails, the payload exceeds [`MAX_RESPONSE_SIZE`], or writing fails.
    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<()> {
        let data = self.serialize()?;
        if data.len() > MAX_RESPONSE_SIZE {
            anyhow::bail!("Response too large: {} bytes (max {MAX_RESPONSE_SIZE})", data.len());
        }
        write_message(writer, &data)
    }

    /// Serialize this response to bytes for transmission.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        postcard::to_stdvec(self).context("Failed to serialize response")
    }
}

impl std::fmt::Display for DaemonStateInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Starting => write!(f, "starting"),
            Self::Running => write!(f, "running"),
            Self::Scanning => write!(f, "scanning"),
            Self::Stopping => write!(f, "stopping"),
        }
    }
}

/// Get the path to the IPC socket/pipe.
///
/// # Examples
///
/// ```
/// let path = filefind_common::get_ipc_path();
/// assert!(!path.as_os_str().is_empty());
/// ```
#[must_use]
pub fn get_ipc_path() -> &'static PathBuf {
    &IPC_PATH
}

/// Write a length-prefixed message to a writer.
///
/// The message is prefixed with a 4-byte big-endian length header followed by the raw message bytes.
///
/// # Examples
///
/// ```
/// use filefind_common::write_message;
///
/// let mut buffer = Vec::new();
/// write_message(&mut buffer, b"hello").expect("write should succeed");
/// assert_eq!(&buffer[..4], &5u32.to_be_bytes());
/// assert_eq!(&buffer[4..], b"hello");
/// ```
///
/// # Errors
///
/// Returns an error if the payload exceeds [`MAX_RESPONSE_SIZE`] or writing fails.
pub fn write_message<W: Write>(writer: &mut W, data: &[u8]) -> Result<()> {
    if data.len() > MAX_RESPONSE_SIZE {
        anyhow::bail!("Message too large to send: {} bytes", data.len());
    }
    let length = u32::try_from(data.len()).context("Message too large to send")?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(data)?;
    writer.flush()?;
    Ok(())
}

/// Read a length-prefixed message from a reader up to [`MAX_RESPONSE_SIZE`] bytes.
///
/// Reads a 4-byte big-endian length header followed by that many bytes of message data.
///
/// # Examples
///
/// ```
/// use filefind_common::{write_message, read_message};
/// use std::io::Cursor;
///
/// let mut buffer = Vec::new();
/// write_message(&mut buffer, b"hello").expect("write should succeed");
///
/// let mut cursor = Cursor::new(buffer);
/// let message = read_message(&mut cursor).expect("read should succeed");
/// assert_eq!(message, b"hello");
/// ```
///
/// # Errors
///
/// Returns an error if reading fails or the message exceeds [`MAX_RESPONSE_SIZE`].
pub fn read_message<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    read_message_with_limit(reader, MAX_RESPONSE_SIZE)
}

/// Read a length-prefixed message from a reader enforcing a caller-specified maximum byte length.
///
/// # Errors
///
/// Returns an error if reading fails or the declared frame length exceeds `max_size`.
pub fn read_message_with_limit<R: Read>(reader: &mut R, max_size: usize) -> Result<Vec<u8>> {
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes)?;
    let length = u32::from_be_bytes(len_bytes) as usize;

    if length > max_size {
        anyhow::bail!("Message too large: {length} bytes (max {max_size})");
    }

    let mut buffer = vec![0u8; length];
    reader.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// Return whether `error` is a Windows `ERROR_PIPE_BUSY` (`231`) error.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
fn is_pipe_busy_error(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(WINDOWS_ERROR_PIPE_BUSY)
}

/// Retry opening a named pipe while the server reports `ERROR_PIPE_BUSY`.
///
/// Stops immediately on success or any non-busy error, and stops once `max_wait` elapses.
/// Between busy failures, invokes `wait_for_pipe` with a bounded wait duration.
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "used by Windows named pipe retries and cross-platform unit tests"
    )
)]
fn open_with_pipe_busy_retry<T>(
    max_wait: Duration,
    mut try_open: impl FnMut() -> std::io::Result<T>,
    mut wait_for_pipe: impl FnMut(Duration),
) -> std::io::Result<T> {
    let deadline = Instant::now() + max_wait;
    loop {
        match try_open() {
            Ok(pipe) => return Ok(pipe),
            Err(error) if is_pipe_busy_error(&error) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(error);
                };
                if remaining.is_zero() {
                    return Err(error);
                }
                wait_for_pipe(remaining.min(PIPE_BUSY_MAX_WAIT));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Resolve a private per-user Unix domain socket path without falling back to a shared fixed `/tmp` socket.
#[cfg(not(windows))]
fn default_unix_socket_path() -> PathBuf {
    let base_dir = dirs::runtime_dir().or_else(dirs::cache_dir).unwrap_or_else(|| {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| format!("pid-{}", std::process::id()));
        std::env::temp_dir().join(format!("filefind-{user}"))
    });
    base_dir.join("filefind").join(format!("{IPC_PIPE_NAME}.sock"))
}

/// Wait up to `timeout` for a Windows named pipe instance to become available.
///
/// Falls back to a brief sleep when `WaitNamedPipeW` returns without a ready instance
/// so callers do not spin in a tight loop while the server recreates the pipe.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "WaitNamedPipeW is a Win32 call taking a NUL-terminated UTF-16 pipe name"
)]
fn wait_for_named_pipe(pipe_path: &Path, timeout: Duration) {
    let wide_path: Vec<u16> = pipe_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX).max(1);
    // SAFETY: `wide_path` is a NUL-terminated UTF-16 string that remains valid for the duration of the call.
    let became_available = unsafe { windows_sys::Win32::System::Pipes::WaitNamedPipeW(wide_path.as_ptr(), timeout_ms) };
    if became_available == 0 {
        std::thread::sleep(timeout.min(PIPE_BUSY_RETRY_DELAY));
    }
}

/// Cancel every pending read and write on a named pipe, so a thread blocked on it returns an error.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "CancelIoEx is a plain Win32 call on a handle the caller keeps open"
)]
fn cancel_pipe_io(pipe: &std::fs::File) {
    // SAFETY: The handle stays valid while `pipe` is borrowed, and a null OVERLAPPED cancels all its I/O.
    unsafe {
        windows_sys::Win32::System::IO::CancelIoEx(pipe.as_raw_handle(), std::ptr::null());
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    #[cfg(windows)]
    use std::sync::mpsc;
    #[cfg(windows)]
    use std::thread;

    use crate::database::DuplicateMatch;
    use crate::types::VolumeType;

    use super::*;

    #[cfg(windows)]
    use std::os::windows::io::FromRawHandle;
    #[cfg(windows)]
    use std::os::windows::io::OwnedHandle;
    #[cfg(windows)]
    use windows_sys::Win32::System::Pipes::CreatePipe;

    #[test]
    fn test_daemon_command_serialization() {
        let commands = vec![
            DaemonCommand::Stop,
            DaemonCommand::GetStatus,
            DaemonCommand::Rescan,
            DaemonCommand::Pause,
            DaemonCommand::Resume,
            DaemonCommand::Ping,
            DaemonCommand::Prune,
            DaemonCommand::Search(SearchQuery {
                patterns: vec!["*.rs".to_string(), "main".to_string()],
                mode: SearchMode::Auto,
                match_all: true,
                case_sensitive: false,
                limit: 500,
            }),
            DaemonCommand::FindDuplicates(DuplicatesQuery {
                drives: vec!["C:".to_string()],
                limit: Some(25),
                options: DuplicateOptions {
                    match_mode: DuplicateMatch::Size,
                    min_size: 1024,
                },
            }),
            DaemonCommand::GetIndexStats,
            DaemonCommand::GetVolumes,
            DaemonCommand::GetVolumeStats { volume_id: None },
            DaemonCommand::GetVolumeStats { volume_id: Some(7) },
        ];

        for command in commands {
            let bytes = command.serialize().expect("serialize");
            let parsed = DaemonCommand::deserialize(&bytes).expect("deserialize");
            assert_eq!(command, parsed);
        }
    }

    #[test]
    fn test_daemon_response_serialization() {
        let entry = FileEntry::new(1, "report.pdf".to_string(), r"C:\docs\report.pdf".to_string(), false);
        let volume = IndexedVolume::new("SERIAL-1".to_string(), "C:".to_string(), VolumeType::Ntfs);
        let responses = vec![
            DaemonResponse::Ok,
            DaemonResponse::Error("test error".to_string()),
            DaemonResponse::Status(DaemonStatus::default()),
            DaemonResponse::Pong,
            DaemonResponse::SearchResults(vec![entry.clone()]),
            DaemonResponse::DuplicateGroups(vec![DuplicateGroup {
                stem: "report".to_string(),
                files: vec![entry],
            }]),
            DaemonResponse::IndexStats(DatabaseStats {
                total_files: 100,
                total_directories: 12,
                volume_count: 2,
                total_size: 4096,
            }),
            DaemonResponse::Volumes(vec![volume]),
            DaemonResponse::VolumeStats(vec![VolumeStatsEntry {
                volume_id: 1,
                stats: VolumeStats {
                    file_count: 50,
                    directory_count: 5,
                    total_size: 2048,
                },
            }]),
        ];

        for response in responses {
            let bytes = response.serialize().expect("serialize");
            let parsed = DaemonResponse::deserialize(&bytes).expect("deserialize");
            assert_eq!(response, parsed);
        }
    }

    #[test]
    fn test_daemon_state_info_display() {
        assert_eq!(DaemonStateInfo::Stopped.to_string(), "stopped");
        assert_eq!(DaemonStateInfo::Starting.to_string(), "starting");
        assert_eq!(DaemonStateInfo::Running.to_string(), "running");
        assert_eq!(DaemonStateInfo::Scanning.to_string(), "scanning");
        assert_eq!(DaemonStateInfo::Stopping.to_string(), "stopping");
    }

    #[test]
    fn test_daemon_status_default() {
        let status = DaemonStatus::default();
        assert_eq!(status.state, DaemonStateInfo::Stopped);
        assert_eq!(status.indexed_files, 0);
        assert_eq!(status.indexed_directories, 0);
        assert_eq!(status.monitored_volumes, 0);
        assert_eq!(status.uptime_seconds, 0);
        assert!(!status.is_paused);
    }

    #[test]
    fn test_get_ipc_path() {
        let path = get_ipc_path();
        #[cfg(windows)]
        assert!(path.to_string_lossy().contains("pipe"));
        #[cfg(not(windows))]
        assert!(path.to_string_lossy().contains("sock") || path.to_string_lossy().contains("filefind"));
    }

    #[test]
    fn test_ipc_client_creation() {
        let client = IpcClient::new();
        assert_eq!(client.timeout, IPC_TIMEOUT);
        assert!(client.pipe_path.is_none());

        let custom_timeout = Duration::from_secs(10);
        let client_custom = IpcClient::with_timeout(custom_timeout);
        assert_eq!(client_custom.timeout, custom_timeout);
        assert!(client_custom.pipe_path.is_none());
    }

    #[test]
    fn test_ipc_client_with_pipe_path() {
        let custom_path = PathBuf::from(r"\\.\pipe\filefind-test-custom");
        let client = IpcClient::new().with_pipe_path(custom_path.clone());

        assert_eq!(
            client.pipe_path.as_ref().expect("pipe_path should be set"),
            &custom_path
        );
        assert_eq!(client.pipe_path(), custom_path.as_path());
    }

    #[test]
    fn test_ipc_client_effective_pipe_path_default() {
        let client = IpcClient::new();
        assert_eq!(client.pipe_path(), get_ipc_path().as_path());
    }

    #[test]
    fn test_ipc_client_no_server_with_custom_path() {
        let temp = tempfile::tempdir().unwrap();
        let client = IpcClient::new().with_pipe_path(temp.path().join("absent-daemon.sock"));

        assert!(!client.is_daemon_running());
        assert!(client.get_status().is_err());
        assert!(client.stop_daemon().is_err());
        assert!(client.rescan().is_err());
        assert!(client.pause().is_err());
        assert!(client.resume().is_err());
        assert!(client.prune().is_err());
        assert!(client.get_index_stats().is_err());
        assert!(client.get_volumes().is_err());
        assert!(client.get_volume_stats(None).is_err());
    }

    #[test]
    fn test_message_size_compact() {
        let command = DaemonCommand::Ping;
        let bytes = command.serialize().expect("serialize");
        assert!(bytes.len() <= 4, "Command should be compact: {} bytes", bytes.len());

        let status = DaemonStatus::default();
        let response = DaemonResponse::Status(status);
        let bytes = response.serialize().expect("serialize");
        assert!(
            bytes.len() < 50,
            "Status response should be compact: {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn test_read_write_message_roundtrip() {
        let original_data = b"test message data";
        let mut cursor = Cursor::new(Vec::new());
        write_message(&mut cursor, original_data).expect("write");

        cursor.set_position(0);
        let read_data = read_message(&mut cursor).expect("read");
        assert_eq!(read_data, original_data);
    }

    #[test]
    fn test_read_message_enforces_request_and_response_limits() {
        let oversized_request = (MAX_REQUEST_SIZE as u32) + 1;
        let mut request_bytes = Vec::new();
        request_bytes.extend_from_slice(&oversized_request.to_be_bytes());
        request_bytes.extend(vec![0u8; 64]);

        let mut cursor = Cursor::new(request_bytes);
        let error = DaemonCommand::read_from(&mut cursor).unwrap_err().to_string();
        assert!(error.contains("too large"), "Unexpected error: {error}");

        let oversized_response = (MAX_RESPONSE_SIZE as u32) + 1;
        let mut response_bytes = Vec::new();
        response_bytes.extend_from_slice(&oversized_response.to_be_bytes());
        response_bytes.extend(vec![0u8; 64]);

        let mut cursor = Cursor::new(response_bytes);
        let error = DaemonResponse::read_from(&mut cursor).unwrap_err().to_string();
        assert!(error.contains("too large"), "Unexpected error: {error}");
    }

    #[test]
    fn test_large_search_results_roundtrip() {
        let entries: Vec<FileEntry> = (0..5_000)
            .map(|index| {
                FileEntry::new(
                    1,
                    format!("document_{index:05}.txt"),
                    format!(r"C:\archive\folder_{:02}\document_{index:05}.txt", index % 50),
                    false,
                )
            })
            .collect();
        let response = DaemonResponse::SearchResults(entries.clone());

        let mut buffer = Vec::new();
        response.write_to(&mut buffer).expect("write large response");
        assert!(buffer.len() > 100_000, "Payload should span multiple 64 KiB chunks");

        let mut cursor = Cursor::new(buffer);
        let decoded = DaemonResponse::read_from(&mut cursor).expect("read large response");
        assert_eq!(decoded, DaemonResponse::SearchResults(entries));
    }

    #[test]
    fn test_write_message_empty() {
        let mut cursor = Cursor::new(Vec::new());
        write_message(&mut cursor, &[]).expect("write empty");
        assert_eq!(cursor.into_inner(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn test_integration_partial_read_and_corrupted_prefix_fail() {
        let mut buffer = Vec::new();
        DaemonResponse::Ok.write_to(&mut buffer).expect("write");
        buffer.truncate(2);
        let mut cursor = Cursor::new(buffer);
        assert!(read_message(&mut cursor).is_err());

        let mut short_buffer = Vec::new();
        short_buffer.extend_from_slice(&100u32.to_be_bytes());
        short_buffer.extend_from_slice(&[0u8; 10]);
        let mut cursor = Cursor::new(short_buffer);
        assert!(read_message(&mut cursor).is_err());
    }

    #[test]
    fn test_integration_multiple_messages_in_sequence() {
        let mut buffer = Vec::new();
        let commands = [DaemonCommand::Ping, DaemonCommand::GetStatus, DaemonCommand::Pause];

        for command in &commands {
            command.write_to(&mut buffer).expect("write");
        }

        let mut cursor = Cursor::new(buffer);
        for expected in &commands {
            let received = DaemonCommand::read_from(&mut cursor).expect("read");
            assert_eq!(&received, expected);
        }
    }

    #[test]
    fn test_deserialize_invalid_and_empty_bytes() {
        let invalid = [0xFF, 0xFF, 0xFF];
        assert!(DaemonCommand::deserialize(&invalid).is_err());
        assert!(DaemonResponse::deserialize(&invalid).is_err());

        assert!(DaemonCommand::deserialize(&[]).is_err());
        assert!(DaemonResponse::deserialize(&[]).is_err());
    }

    #[cfg(windows)]
    #[expect(
        unsafe_code,
        reason = "creating an anonymous pipe through the Win32 API for the test"
    )]
    fn create_test_pipe() -> (std::fs::File, std::fs::File) {
        let mut read_handle = std::ptr::null_mut();
        let mut write_handle = std::ptr::null_mut();

        let result = unsafe { CreatePipe(&raw mut read_handle, &raw mut write_handle, std::ptr::null(), 0) };
        assert!(result != 0, "Failed to create pipe");

        unsafe {
            let read_owned = OwnedHandle::from_raw_handle(read_handle);
            let write_owned = OwnedHandle::from_raw_handle(write_handle);
            (std::fs::File::from(read_owned), std::fs::File::from(write_owned))
        }
    }

    #[test]
    #[cfg(windows)]
    fn test_real_pipe_threaded_communication() {
        let (mut reader, mut writer) = create_test_pipe();
        let (tx, rx) = mpsc::channel();

        let writer_handle = thread::spawn(move || {
            let commands = [DaemonCommand::Ping, DaemonCommand::GetStatus, DaemonCommand::Stop];
            for command in commands {
                command.write_to(&mut writer).expect("write");
            }
        });

        let reader_handle = thread::spawn(move || {
            let mut received = Vec::new();
            for _ in 0..3 {
                received.push(DaemonCommand::read_from(&mut reader).expect("read"));
            }
            tx.send(received).expect("send to channel");
        });

        writer_handle.join().expect("writer thread");
        reader_handle.join().expect("reader thread");

        let received = rx.recv().expect("receive from channel");
        assert_eq!(
            received,
            vec![DaemonCommand::Ping, DaemonCommand::GetStatus, DaemonCommand::Stop]
        );
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_windows_client_timeout {
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::sync::mpsc;
    use std::time::Instant;

    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use super::*;

    /// Serve one client on a new pipe that reads the command and never answers.
    #[allow(unsafe_code, reason = "creating and connecting a raw named pipe server for the test")]
    fn spawn_silent_server(pipe_path: &Path) -> mpsc::Receiver<()> {
        let wide: Vec<u16> = pipe_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (ready_sender, ready_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: The name is a NUL terminated wide string and no security attributes are passed.
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    65536,
                    65536,
                    0,
                    std::ptr::null(),
                )
            };
            assert!(
                handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                "CreateNamedPipeW failed: {}",
                std::io::Error::last_os_error()
            );
            // SAFETY: The handle was just created and is owned here.
            let pipe = std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(handle) });
            ready_sender.send(()).unwrap();
            // SAFETY: The pipe handle is valid for the lifetime of `pipe`.
            unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
            let mut command = [0_u8; 16];
            let _ = (&pipe).read(&mut command);
            std::thread::sleep(Duration::from_secs(10));
            drop(pipe);
        });
        ready_receiver
    }

    #[test]
    fn a_server_that_never_answers_times_out() {
        let pipe_path = PathBuf::from(format!(r"\\.\pipe\filefind-test-silent-{}", std::process::id()));
        spawn_silent_server(&pipe_path).recv().unwrap();
        let client = IpcClient::with_timeout(Duration::from_millis(300)).with_pipe_path(pipe_path);

        let (sender, receiver) = mpsc::channel();
        let start = Instant::now();
        std::thread::spawn(move || {
            let _ = sender.send(client.send_command(DaemonCommand::Ping));
        });
        let result = receiver.recv_timeout(Duration::from_secs(5));

        assert!(matches!(result, Ok(Err(_))), "the client did not time out: {result:?}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}

#[cfg(test)]
mod test_pipe_busy_retry {
    use super::*;

    #[test]
    fn recognizes_windows_error_pipe_busy_code() {
        let busy = std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY);
        let other = std::io::Error::from_raw_os_error(2);

        assert!(is_pipe_busy_error(&busy));
        assert!(!is_pipe_busy_error(&other));
        assert!(!is_pipe_busy_error(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing"
        )));
    }

    #[test]
    fn retries_transient_pipe_busy_errors_until_open_succeeds() {
        let mut attempts = 0usize;
        let mut wait_durations = Vec::new();

        let result = open_with_pipe_busy_retry(
            Duration::from_secs(1),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY))
                } else {
                    Ok("connected")
                }
            },
            |duration| wait_durations.push(duration),
        )
        .unwrap();

        assert_eq!(result, "connected");
        assert_eq!(attempts, 3);
        assert_eq!(wait_durations.len(), 2);
        assert!(wait_durations.iter().all(|duration| *duration <= PIPE_BUSY_MAX_WAIT));
    }

    #[test]
    fn does_not_retry_non_busy_errors() {
        let mut attempts = 0usize;
        let mut waits = 0usize;

        let error = open_with_pipe_busy_retry::<()>(
            Duration::from_secs(1),
            || {
                attempts += 1;
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "pipe missing"))
            },
            |_| waits += 1,
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(attempts, 1);
        assert_eq!(waits, 0);
    }

    #[test]
    fn returns_pipe_busy_error_when_retry_budget_expires() {
        let mut attempts = 0usize;

        let error = open_with_pipe_busy_retry::<()>(
            Duration::from_millis(30),
            || {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(WINDOWS_ERROR_PIPE_BUSY))
            },
            |duration| std::thread::sleep(duration.min(Duration::from_millis(10))),
        )
        .unwrap_err();

        assert!(is_pipe_busy_error(&error));
        assert!(attempts >= 2);
    }
}

//! Local web dashboard and HTTP/SSE API server for `filefind`.
//!
//! Shares the `@cli-tools/web-theme` design system via [`cli_tools_web`]
//! and supports both in-process daemon/offline [`filefind_common::MemoryIndex`]
//! access and zero-duplication IPC proxying to a running `filefindd` daemon.

pub mod actions;
pub mod charts;
pub mod routes;
pub mod source;
pub mod state;

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use filefind_common::{PathMapping, WebConfig};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub use crate::routes::build_router;
pub use crate::source::{
    DaemonControl, DaemonStatusSnapshot, InProcessSource, IpcSource, VolumeOverviewRow, WebDataSource,
};
pub use crate::state::{AppState, CSRF_HEADER_NAME, TrustedAuthority};

/// Timeout used when probing whether a `filefind-web` server is already listening.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// Configuration options for starting the `filefind-web` HTTP server.
#[derive(Debug, Clone)]
pub struct WebServerOptions {
    /// Interface to bind to (must be loopback unless `allow_non_loopback` is set).
    pub host: String,
    /// TCP port to listen on (`0` chooses an ephemeral port).
    pub port: u16,
    /// Whether `POST /api/files/trash` and `POST /api/files/move` are allowed.
    pub allow_mutations: bool,
    /// Default number of search rows returned per page.
    pub default_page_size: usize,
    /// UNC-to-mapped-drive display mappings.
    pub path_mappings: Vec<PathMapping>,
    /// Explicitly allow binding to a non-loopback interface.
    pub allow_non_loopback: bool,
}

/// Handle to a background `filefind-web` server spawned on a Tokio runtime.
pub struct RunningWebServer {
    /// Bound socket address (including ephemeral port if `port == 0`).
    bound_addr: SocketAddr,
    /// One-shot channel triggering graceful Axum shutdown.
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Background Tokio task running `axum::serve`.
    join_handle: Option<JoinHandle<Result<()>>>,
}

impl Default for WebServerOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 7878,
            allow_mutations: true,
            default_page_size: 100,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        }
    }
}

impl WebServerOptions {
    /// Construct [`WebServerOptions`] from a [`WebConfig`] and configured path mappings.
    #[must_use]
    pub fn from_config(config: &WebConfig, path_mappings: Vec<PathMapping>) -> Self {
        Self {
            host: config.host.clone(),
            port: config.port,
            allow_mutations: config.allow_mutations,
            default_page_size: config.page_size,
            path_mappings,
            allow_non_loopback: false,
        }
    }
}

impl RunningWebServer {
    /// Return the bound [`SocketAddr`].
    #[must_use]
    pub const fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    /// Return the local HTTP URL for this server (for example `http://127.0.0.1:7878`).
    #[must_use]
    pub fn url(&self) -> String {
        format_server_url(self.bound_addr)
    }

    /// Signal the server to shut down gracefully and await task completion.
    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown_tx.take() {
            let _ = sender.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for RunningWebServer {
    fn drop(&mut self) {
        if let Some(sender) = self.shutdown_tx.take() {
            let _ = sender.send(());
        }
    }
}

/// Bind and spawn the `filefind-web` HTTP server as a background Tokio task.
///
/// # Errors
/// Returns an error if the bind address is non-loopback without opt-in or if binding fails.
pub async fn start_web_server(source: Arc<WebDataSource>, options: WebServerOptions) -> Result<RunningWebServer> {
    let listener = bind_listener(&options).await?;
    let bound_addr = listener.local_addr().context("Failed to read bound socket address")?;
    let authority = TrustedAuthority::from_bound_addr(bound_addr, &options.host);
    let state = AppState::with_authority(
        source,
        options.allow_mutations,
        options.default_page_size,
        &options.path_mappings,
        authority,
    );
    let router = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let join_handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .context("filefind-web HTTP server exited with an error")
    });

    Ok(RunningWebServer {
        bound_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

/// Bind and run the `filefind-web` HTTP server in the foreground until `shutdown` resolves.
///
/// Invokes `on_ready` with the bound URL as soon as the TCP listener is ready to accept connections.
///
/// # Errors
/// Returns an error if binding fails or the server encounters an unrecoverable error.
pub async fn run_web_server<F, Fut>(
    source: Arc<WebDataSource>,
    options: WebServerOptions,
    on_ready: F,
    shutdown: Fut,
) -> Result<()>
where
    F: FnOnce(&str),
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = bind_listener(&options).await?;
    let bound_addr = listener.local_addr().context("Failed to read bound socket address")?;
    let url = format_server_url(bound_addr);
    let authority = TrustedAuthority::from_bound_addr(bound_addr, &options.host);
    let state = AppState::with_authority(
        source,
        options.allow_mutations,
        options.default_page_size,
        &options.path_mappings,
        authority,
    );
    let router = build_router(state);
    on_ready(&url);

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .context("filefind-web HTTP server exited with an error")
}

/// Probe `http://<host>:<port>/api/health` to check whether a `filefind-web` instance is already running.
#[must_use]
pub fn check_existing_server(host: &str, port: u16) -> bool {
    let connect_host = if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1"
    } else {
        host.trim_start_matches('[').trim_end_matches(']')
    };
    let Ok(mut addrs) = (connect_host, port).to_socket_addrs() else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(HEALTH_PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_PROBE_TIMEOUT));
    let host_header = format_socket_target(host, port);
    let request = format!("GET /api/health HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buffer = [0u8; 2048];
    let mut received = Vec::new();
    while received.len() < buffer.len() {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(bytes_read) => {
                if let Some(chunk) = buffer.get(..bytes_read) {
                    received.extend_from_slice(chunk);
                }
                let text = String::from_utf8_lossy(&received);
                if text.starts_with("HTTP/1.1 200") && text.contains("\"status\":\"ok\"") {
                    return true;
                }
            }
        }
    }
    let response = String::from_utf8_lossy(&received);
    response.starts_with("HTTP/1.1 200") && response.contains("\"status\":\"ok\"")
}

/// Format the clickable HTTP URL for a host/port pair.
#[must_use]
pub fn format_host_port_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Open `url` in the system's default web browser without inheriting stdio.
///
/// # Errors
/// Returns an error if spawning the OS browser launcher fails.
pub fn open_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to launch browser for {url}"))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to launch browser for {url}"))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to launch browser for {url}"))?;
        Ok(())
    }
}

/// Validate host binding policy and bind a TCP listener.
async fn bind_listener(options: &WebServerOptions) -> Result<TcpListener> {
    let bind_host = validate_bind_host(&options.host, options.allow_non_loopback)?;
    let addr = format_socket_target(&bind_host, options.port);
    TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind filefind-web HTTP server on {addr}"))
}

/// Validate that `host` is a loopback address unless `allow_non_loopback` is explicitly set.
fn validate_bind_host(host: &str, allow_non_loopback: bool) -> Result<String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Ok("127.0.0.1".to_string());
    }
    if trimmed.eq_ignore_ascii_case("localhost") {
        return Ok("127.0.0.1".to_string());
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        if !ip.is_loopback() && !allow_non_loopback {
            bail!("Refusing to bind filefind-web to non-loopback address {trimmed}; use 127.0.0.1 or ::1");
        }
        return Ok(trimmed.to_string());
    }
    if !allow_non_loopback {
        bail!("Refusing to bind filefind-web to non-loopback host {trimmed}; use 127.0.0.1 or localhost");
    }
    Ok(trimmed.to_string())
}

/// Format a [`SocketAddr`] as an `http://` URL.
fn format_server_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("http://{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("http://[{}]:{}", v6.ip(), v6.port()),
    }
}

/// Format host and port for `TcpListener::bind`.
fn format_socket_target(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

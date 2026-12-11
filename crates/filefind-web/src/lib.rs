//! Local web dashboard and HTTP/SSE API server for `filefind`.
//!
//! Shares the `@cli-tools/web-theme` design system via [`cli_tools_web`]
//! and supports both in-process daemon/offline [`filefind_common::MemoryIndex`]
//! access and zero-duplication IPC proxying to a running `filefindd` daemon.

pub mod actions;
pub mod charts;
pub mod errors;
pub mod routes;
pub mod source;
pub mod state;

use std::future::IntoFuture;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use filefind_common::{PathMapping, WebConfig};
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

pub use crate::actions::{FileActionItemResult, FileActionReport, IndexSyncStatus};
pub use crate::errors::ApiError;
pub use crate::routes::{WEB_SERVICE_NAME, WebHealthResponse, build_router};
pub use crate::source::{
    DaemonControl, DaemonStatusSnapshot, DataSourceKind, InProcessSource, IpcSource, ReconcileOutcome,
    VolumeOverviewRow, WebDataSource,
};
pub use crate::state::{AppState, CSRF_HEADER_NAME, TrustedAuthority};

/// Maximum time to wait for in-flight HTTP requests to drain after a shutdown signal.
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout used when probing whether a `filefind-web` server is already listening.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// Maximum number of bytes read from a health probe HTTP response.
const MAX_HEALTH_RESPONSE_BYTES: usize = 16 * 1024;
/// Windows process creation flag that starts a console program without a console window.
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

/// Outcome of probing `http://<host>:<port>/api/health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerProbe {
    /// No listener accepted a TCP connection on the target address.
    NotRunning,
    /// A `filefind-web` dashboard returned structured health metadata.
    FilefindWeb(WebHealthResponse),
    /// Another process is bound to the port and is not a compatible `filefind-web` endpoint.
    OtherListener,
}

/// Reuse decision for launching or attaching to a `filefind-web` dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReuseDecision {
    /// No server is bound.
    /// Start a new `filefind-web` listener.
    StartNew,
    /// An already running `filefind-web` server satisfies all policy and identity requirements.
    ReuseExisting(WebHealthResponse),
    /// The target port is occupied by an incompatible dashboard or unrelated listener.
    Incompatible {
        /// Human-readable reason explaining why reuse was refused.
        reason: String,
    },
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
    let (sse_shutdown_tx, sse_shutdown_rx) = watch::channel(false);
    let state = AppState::with_authority(
        source,
        options.allow_mutations,
        options.default_page_size,
        &options.path_mappings,
        authority,
    )
    .with_shutdown(sse_shutdown_rx);
    let router = build_router(state);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let join_handle = tokio::spawn(async move {
        serve_with_bounded_shutdown(
            listener,
            router,
            async move {
                let _ = shutdown_rx.await;
            },
            sse_shutdown_tx,
            SHUTDOWN_DRAIN_TIMEOUT,
        )
        .await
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
    let (sse_shutdown_tx, sse_shutdown_rx) = watch::channel(false);
    let state = AppState::with_authority(
        source,
        options.allow_mutations,
        options.default_page_size,
        &options.path_mappings,
        authority,
    )
    .with_shutdown(sse_shutdown_rx);
    let router = build_router(state);
    on_ready(&url);

    serve_with_bounded_shutdown(listener, router, shutdown, sse_shutdown_tx, SHUTDOWN_DRAIN_TIMEOUT).await
}

/// Register OS shutdown signal handlers eagerly and return a future resolving on `SIGINT`, Unix `SIGTERM`,
/// or a Windows console event.
///
/// On Windows the console events are Ctrl+Break, closing the console window, logging off, and system shutdown.
/// Windows ends the process a few seconds after the last three, which is the time the server has to drain.
/// Eager registration surfaces platform signal-handler errors at startup rather than panicking during shutdown.
///
/// # Errors
/// Returns an error if the Unix `SIGTERM` signal handler or a Windows console event handler cannot be installed.
pub fn shutdown_signal() -> Result<impl std::future::Future<Output = ()> + Send + 'static> {
    #[cfg(unix)]
    let mut terminate = signal::unix::signal(signal::unix::SignalKind::terminate())
        .context("Failed to install SIGTERM signal handler")?;
    #[cfg(windows)]
    let mut ctrl_break = signal::windows::ctrl_break().context("Failed to install Ctrl+Break handler")?;
    #[cfg(windows)]
    let mut ctrl_close = signal::windows::ctrl_close().context("Failed to install console close handler")?;
    #[cfg(windows)]
    let mut ctrl_logoff = signal::windows::ctrl_logoff().context("Failed to install logoff handler")?;
    #[cfg(windows)]
    let mut ctrl_shutdown = signal::windows::ctrl_shutdown().context("Failed to install shutdown handler")?;

    Ok(async move {
        let ctrl_c = async {
            if let Err(error) = signal::ctrl_c().await {
                tracing::warn!(%error, "Ctrl+C signal listener failed");
                std::future::pending::<()>().await;
            }
        };

        #[cfg(unix)]
        let terminate_future = async {
            let _ = terminate.recv().await;
        };

        #[cfg(windows)]
        let terminate_future = async {
            tokio::select! {
                _ = ctrl_break.recv() => {},
                _ = ctrl_close.recv() => {},
                _ = ctrl_logoff.recv() => {},
                _ = ctrl_shutdown.recv() => {},
            }
        };

        #[cfg(not(any(unix, windows)))]
        let terminate_future = std::future::pending::<()>();

        tokio::select! {
            () = ctrl_c => {},
            () = terminate_future => {},
        }
    })
}

/// Probe `http://<host>:<port>/api/health` and parse structured `filefind-web` capabilities.
#[must_use]
pub fn probe_existing_server(host: &str, port: u16) -> ServerProbe {
    if port == 0 {
        return ServerProbe::NotRunning;
    }
    let connect_host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let Ok(addrs) = (connect_host, port).to_socket_addrs() else {
        return ServerProbe::NotRunning;
    };

    let mut connected_stream = None;
    for addr in addrs {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT) {
            connected_stream = Some(stream);
            break;
        }
    }
    let Some(mut stream) = connected_stream else {
        return ServerProbe::NotRunning;
    };

    let _ = stream.set_read_timeout(Some(HEALTH_PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEALTH_PROBE_TIMEOUT));
    let host_header = format_socket_target(host, port);
    let request = format!("GET /api/health HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return ServerProbe::OtherListener;
    }

    let mut buffer = [0u8; 2048];
    let mut received = Vec::new();
    while received.len() < MAX_HEALTH_RESPONSE_BYTES {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(bytes_read) => {
                let remaining = MAX_HEALTH_RESPONSE_BYTES.saturating_sub(received.len());
                let take = bytes_read.min(remaining);
                if let Some(chunk) = buffer.get(..take) {
                    received.extend_from_slice(chunk);
                }
            }
        }
    }

    parse_health_http_response(&received).map_or(ServerProbe::OtherListener, ServerProbe::FilefindWeb)
}

/// Evaluate whether an existing listener on `url` can be safely reused for the caller's policy.
#[must_use]
pub fn evaluate_server_reuse(
    probe: ServerProbe,
    expected_database_id: &str,
    desired_allow_mutations: bool,
    daemon_is_live: bool,
    url: &str,
) -> ReuseDecision {
    match probe {
        ServerProbe::NotRunning => ReuseDecision::StartNew,
        ServerProbe::OtherListener => ReuseDecision::Incompatible {
            reason: format!(
                "Another listener is already bound at {url} and is not a filefind-web dashboard; \
                 stop it or pass a different --port (or --port 0)"
            ),
        },
        ServerProbe::FilefindWeb(health) => {
            if health.database_id.as_deref() != Some(expected_database_id) {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "The filefind-web server at {url} serves a different index database; \
                         pass a different --port (or --port 0)"
                    ),
                };
            }
            if !desired_allow_mutations && health.allow_mutations {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "Refusing to attach a read-only request to the write-enabled filefind-web server at {url}; \
                         pass a different --port (or --port 0)"
                    ),
                };
            }
            if desired_allow_mutations && !health.allow_mutations {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "The filefind-web server at {url} is read-only (mutations disabled); \
                         pass --read-only to attach or use a different --port (or --port 0)"
                    ),
                };
            }
            if daemon_is_live && health.source == DataSourceKind::OfflineDatabase {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "The filefind-web server at {url} is serving an offline database snapshot while filefindd is live; \
                         stop it or pass a different --port (or --port 0)"
                    ),
                };
            }
            ReuseDecision::ReuseExisting(health)
        }
    }
}

/// Probe `http://<host>:<port>/api/health` to check whether a `filefind-web` instance is already running.
#[must_use]
pub fn check_existing_server(host: &str, port: u16) -> bool {
    matches!(probe_existing_server(host, port), ServerProbe::FilefindWeb(_))
}

/// Return whether an error chain contains an `io::ErrorKind::AddrInUse` bind failure.
#[must_use]
pub fn is_addr_in_use(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::AddrInUse)
    })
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
        // Without the flag a caller that has no console, such as the detached daemon, flashes a console window.
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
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

/// Serve `router` on `listener` until `shutdown` resolves, cancelling SSE streams and bounding connection drain.
async fn serve_with_bounded_shutdown<Fut>(
    listener: TcpListener,
    router: axum::Router,
    shutdown: Fut,
    sse_shutdown_tx: watch::Sender<bool>,
    drain_timeout: Duration,
) -> Result<()>
where
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (axum_shutdown_tx, axum_shutdown_rx) = oneshot::channel::<()>();
    let mut server_future = Box::pin(
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = axum_shutdown_rx.await;
            })
            .into_future(),
    );

    let server_result = tokio::select! {
        result = &mut server_future => result,
        () = shutdown => {
            let _ = sse_shutdown_tx.send(true);
            let _ = axum_shutdown_tx.send(());
            tokio::time::timeout(drain_timeout, &mut server_future)
                .await
                .unwrap_or_else(|_| {
                    tracing::warn!(
                        timeout_ms = drain_timeout.as_millis(),
                        "filefind-web graceful shutdown drain timed out; stopping server"
                    );
                    Ok(())
                })
        }
    };

    server_result.context("filefind-web HTTP server exited with an error")
}

/// Parse an HTTP/1.x `200 OK` response body from `GET /api/health` into [`WebHealthResponse`].
fn parse_health_http_response(raw_response: &[u8]) -> Option<WebHealthResponse> {
    let text = std::str::from_utf8(raw_response).ok()?;
    let (headers, body) = text.split_once("\r\n\r\n")?;
    let status_line = headers.lines().next()?;
    if !status_line.starts_with("HTTP/1.1 200") && !status_line.starts_with("HTTP/1.0 200") {
        return None;
    }
    let health: WebHealthResponse = serde_json::from_str(body.trim()).ok()?;
    if health.service == WEB_SERVICE_NAME && health.status == "ok" {
        Some(health)
    } else {
        None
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
    let ip_candidate = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = ip_candidate.parse::<IpAddr>() {
        if !ip.is_loopback() && !allow_non_loopback {
            bail!("Refusing to bind filefind-web to non-loopback address {ip_candidate}; use 127.0.0.1 or ::1");
        }
        return Ok(ip_candidate.to_string());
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

#[cfg(test)]
mod test_health_and_bind_helpers {
    use super::*;

    #[test]
    fn is_addr_in_use_matches_only_addr_in_use_errors() {
        let in_use =
            anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::AddrInUse, "busy")).context("bind failed");
        assert!(is_addr_in_use(&in_use));

        let denied = anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
            .context("bind failed");
        assert!(!is_addr_in_use(&denied));
    }

    #[test]
    fn parse_health_http_response_validates_status_service_and_framing() {
        let valid_body = serde_json::to_string(&WebHealthResponse {
            service: WEB_SERVICE_NAME.to_string(),
            status: "ok".to_string(),
            source: DataSourceKind::EmbeddedDaemon,
            generation: 7,
            allow_mutations: true,
            database_id: Some("/tmp/test.redb".to_string()),
        })
        .unwrap();
        let valid_v11 = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{valid_body}");
        let parsed_v11 = parse_health_http_response(valid_v11.as_bytes()).expect("valid HTTP/1.1 health");
        assert_eq!(parsed_v11.generation, 7);
        assert!(parsed_v11.allow_mutations);

        let valid_v10 = format!("HTTP/1.0 200 OK\r\n\r\n{valid_body}");
        assert!(parse_health_http_response(valid_v10.as_bytes()).is_some());

        let non_200 = format!("HTTP/1.1 500 Internal Server Error\r\n\r\n{valid_body}");
        assert!(parse_health_http_response(non_200.as_bytes()).is_none());

        let wrong_service_body = serde_json::to_string(&WebHealthResponse {
            service: "other-app".to_string(),
            status: "ok".to_string(),
            source: DataSourceKind::EmbeddedDaemon,
            generation: 7,
            allow_mutations: false,
            database_id: None,
        })
        .unwrap();
        let wrong_service = format!("HTTP/1.1 200 OK\r\n\r\n{wrong_service_body}");
        assert!(parse_health_http_response(wrong_service.as_bytes()).is_none());

        let wrong_status_body = serde_json::to_string(&WebHealthResponse {
            service: WEB_SERVICE_NAME.to_string(),
            status: "degraded".to_string(),
            source: DataSourceKind::EmbeddedDaemon,
            generation: 7,
            allow_mutations: false,
            database_id: None,
        })
        .unwrap();
        let wrong_status = format!("HTTP/1.1 200 OK\r\n\r\n{wrong_status_body}");
        assert!(parse_health_http_response(wrong_status.as_bytes()).is_none());

        assert!(parse_health_http_response(b"not an http response").is_none());
    }

    #[test]
    fn validate_bind_host_accepts_bracketed_ipv6_loopback() {
        assert_eq!(validate_bind_host("[::1]", false).unwrap(), "::1");
        assert_eq!(validate_bind_host("::1", false).unwrap(), "::1");
        assert!(validate_bind_host("[2001:db8::1]", false).is_err());
        assert_eq!(validate_bind_host("[2001:db8::1]", true).unwrap(), "2001:db8::1");
    }
}

#[cfg(test)]
mod test_bounded_shutdown {
    use axum::Router;
    use axum::routing::get;
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[tokio::test]
    async fn shutdown_signal_stays_pending_without_a_signal() {
        let signal = shutdown_signal().expect("shutdown signal should register");

        let waited = tokio::time::timeout(Duration::from_millis(100), signal).await;

        assert!(waited.is_err(), "no signal was sent, so the future must not resolve");
    }

    #[tokio::test]
    async fn shutdown_signal_registers_cleanly() {
        let _signal = shutdown_signal().expect("shutdown signal should register");
    }

    #[tokio::test]
    async fn bounded_shutdown_cancels_stalled_request_after_drain_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (request_entered_tx, request_entered_rx) = oneshot::channel::<()>();
        let entered_cell = Arc::new(tokio::sync::Mutex::new(Some(request_entered_tx)));

        let router = Router::new().route(
            "/slow",
            get(move || {
                let entered_cell = Arc::clone(&entered_cell);
                async move {
                    let sender = entered_cell.lock().await.take();
                    if let Some(tx) = sender {
                        let _ = tx.send(());
                    }
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    "done"
                }
            }),
        );

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let (sse_shutdown_tx, mut sse_shutdown_rx) = watch::channel(false);
        let drain_timeout = Duration::from_millis(80);
        let server_task = tokio::spawn(async move {
            serve_with_bounded_shutdown(
                listener,
                router,
                async move {
                    let _ = shutdown_rx.await;
                },
                sse_shutdown_tx,
                drain_timeout,
            )
            .await
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!("GET /slow HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        client.write_all(req.as_bytes()).await.unwrap();
        request_entered_rx.await.unwrap();

        let _ = shutdown_tx.send(());
        let outcome = tokio::time::timeout(Duration::from_secs(1), server_task)
            .await
            .expect("bounded drain must not hang waiting for 30s handler")
            .unwrap();
        assert!(outcome.is_ok());
        assert!(*sse_shutdown_rx.borrow_and_update());
        drop(client);
    }
}

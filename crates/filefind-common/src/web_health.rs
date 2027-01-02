//! Health check of a `filefind-web` dashboard and the rules for reusing one that already runs.
//!
//! The dashboard answers `GET /api/health` with a [`WebHealthResponse`].
//! The CLI, the daemon, and the tray probe the configured address with [`probe_existing_server`],
//! and [`evaluate_server_reuse`] decides whether the dashboard found there can be opened.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Service marker returned by `GET /api/health` to distinguish `filefind-web` from unrelated listeners.
pub const WEB_SERVICE_NAME: &str = "filefind-web";
/// Host of the dashboard when the configured one is empty.
const DEFAULT_HOST: &str = "127.0.0.1";
/// Timeout used when probing whether a `filefind-web` server is already listening.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
/// Maximum number of bytes read from a health probe HTTP response.
const MAX_HEALTH_RESPONSE_BYTES: usize = 16 * 1024;

/// Structured health and capability payload returned by `GET /api/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebHealthResponse {
    /// Service marker identifying `filefind-web`.
    pub service: String,
    /// Health status string (`"ok"`).
    pub status: String,
    /// Active backend data source mode.
    pub source: DataSourceKind,
    /// Newest index generation the server holds, or zero while it holds none.
    pub generation: u64,
    /// Whether file move and trash mutations are enabled.
    pub allow_mutations: bool,
    /// Canonical database identity string, when known.
    pub database_id: Option<String>,
}

/// Backend data source operating mode reported to the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSourceKind {
    /// Embedded inside `filefindd`, sharing `Arc<RwLock<MemoryIndex>>` with zero extra RAM.
    EmbeddedDaemon,
    /// Standalone web server querying a running `filefindd` over postcard IPC.
    DaemonIpc,
    /// Standalone web server reading `filefind.redb` directly while the daemon is stopped.
    OfflineDatabase,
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
        /// What `filefind web` can be told to do instead, for callers that take its arguments.
        advice: &'static str,
    },
}

/// Probe `http://<host>:<port>/api/health` and parse structured `filefind-web` capabilities.
#[must_use]
pub fn probe_existing_server(host: &str, port: u16) -> ServerProbe {
    if port == 0 {
        return ServerProbe::NotRunning;
    }
    let Ok(addrs) = (normalize_host(host), port).to_socket_addrs() else {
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
            reason: format!("Another listener is already bound at {url} and is not a filefind-web dashboard"),
            advice: "stop it or pass a different --port (or --port 0)",
        },
        ServerProbe::FilefindWeb(health) => {
            if health.database_id.as_deref() != Some(expected_database_id) {
                return ReuseDecision::Incompatible {
                    reason: format!("The filefind-web server at {url} serves a different index database"),
                    advice: "pass a different --port (or --port 0)",
                };
            }
            if !desired_allow_mutations && health.allow_mutations {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "Refusing to attach a read-only request to the write-enabled filefind-web server at {url}"
                    ),
                    advice: "pass a different --port (or --port 0)",
                };
            }
            if desired_allow_mutations && !health.allow_mutations {
                return ReuseDecision::Incompatible {
                    reason: format!("The filefind-web server at {url} is read-only (mutations disabled)"),
                    advice: "pass --read-only to attach or use a different --port (or --port 0)",
                };
            }
            if daemon_is_live && health.source == DataSourceKind::OfflineDatabase {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "The filefind-web server at {url} is serving an offline database snapshot while filefindd is live"
                    ),
                    advice: "stop it or pass a different --port (or --port 0)",
                };
            }
            if !daemon_is_live && health.source == DataSourceKind::DaemonIpc {
                return ReuseDecision::Incompatible {
                    reason: format!(
                        "The filefind-web server at {url} reads the index from filefindd, which is not running"
                    ),
                    advice: "start filefindd, stop the server, or pass a different --port (or --port 0)",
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

/// The host a server binds and a probe connects to for a configured `host`.
///
/// Surrounding spaces and the brackets of an IPv6 literal are dropped, and an empty host is the loopback address.
#[must_use]
pub fn normalize_host(host: &str) -> &str {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']').trim();
    if host.is_empty() { DEFAULT_HOST } else { host }
}

/// Format the clickable HTTP URL for a host/port pair.
#[must_use]
pub fn format_host_port_url(host: &str, port: u16) -> String {
    format!("http://{}", format_socket_target(host, port))
}

/// Format `host:port` for a socket address or an HTTP `Host` header, with brackets around an IPv6 literal.
#[must_use]
pub fn format_socket_target(host: &str, port: u16) -> String {
    let host = normalize_host(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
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

#[cfg(test)]
mod test_web_health {
    use std::net::TcpListener;

    use super::*;

    /// Serve one response with `body` on a free port, and return the port with the thread that serves it.
    fn serve_once(body: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut discard = [0u8; 512];
                let _ = stream.read(&mut discard);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, thread)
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
    fn formats_ipv4_hostname_and_ipv6_web_urls() {
        assert_eq!(format_host_port_url("127.0.0.1", 7878), "http://127.0.0.1:7878");
        assert_eq!(format_host_port_url("localhost", 8080), "http://localhost:8080");
        assert_eq!(format_host_port_url("::1", 7878), "http://[::1]:7878");
        assert_eq!(format_host_port_url("[::1]", 7878), "http://[::1]:7878");
    }

    #[test]
    fn formats_socket_targets_with_bracketed_ipv6() {
        assert_eq!(format_socket_target("127.0.0.1", 7878), "127.0.0.1:7878");
        assert_eq!(format_socket_target("::1", 7878), "[::1]:7878");
        assert_eq!(format_socket_target("[::1]", 7878), "[::1]:7878");
    }

    #[test]
    fn probes_running_health_endpoint_and_enforces_identity_and_policy() {
        let url = "http://127.0.0.1:7878";
        let (valid_port, valid_thread) = serve_once(
            r#"{"service":"filefind-web","status":"ok","source":"embedded_daemon","generation":1,"allow_mutations":true,"database_id":"/db/a.redb"}"#,
        );

        let probe = probe_existing_server("127.0.0.1", valid_port);
        valid_thread.join().unwrap();
        assert!(matches!(probe, ServerProbe::FilefindWeb(_)));
        assert!(matches!(
            evaluate_server_reuse(probe.clone(), "/db/a.redb", true, true, url),
            ReuseDecision::ReuseExisting(_)
        ));
        assert!(matches!(
            evaluate_server_reuse(probe.clone(), "/db/a.redb", false, true, url),
            ReuseDecision::Incompatible { .. }
        ));
        assert!(matches!(
            evaluate_server_reuse(probe, "/db/other.redb", true, true, url),
            ReuseDecision::Incompatible { .. }
        ));

        // An unrelated HTTP server that returns {"status":"ok"} is not filefind-web.
        let (other_port, other_thread) = serve_once(r#"{"status":"ok"}"#);
        assert_eq!(
            probe_existing_server("127.0.0.1", other_port),
            ServerProbe::OtherListener
        );
        other_thread.join().unwrap();

        // A closed port and the ephemeral port 0 have no server.
        assert_eq!(probe_existing_server("127.0.0.1", valid_port), ServerProbe::NotRunning);
        assert_eq!(probe_existing_server("127.0.0.1", 0), ServerProbe::NotRunning);
    }

    #[test]
    fn empty_and_padded_hosts_reach_the_loopback_address() {
        for host in ["", "  ", " 127.0.0.1 ", "[127.0.0.1]"] {
            let (port, thread) = serve_once(
                r#"{"service":"filefind-web","status":"ok","source":"embedded_daemon","generation":1,"allow_mutations":true,"database_id":null}"#,
            );
            let probe = probe_existing_server(host, port);
            if probe == ServerProbe::NotRunning {
                // The server thread waits for one client.
                drop(TcpStream::connect(("127.0.0.1", port)));
            }
            thread.join().unwrap();
            assert!(matches!(probe, ServerProbe::FilefindWeb(_)), "{host:?}: {probe:?}");
            assert_eq!(format_socket_target(host, 7878), "127.0.0.1:7878", "{host:?}");
            assert_eq!(format_host_port_url(host, 7878), "http://127.0.0.1:7878", "{host:?}");
        }
        assert_eq!(format_socket_target(" ::1 ", 7878), "[::1]:7878");
    }

    #[test]
    fn a_dashboard_that_asks_a_stopped_daemon_is_not_reused() {
        let health = |source| {
            ServerProbe::FilefindWeb(WebHealthResponse {
                service: WEB_SERVICE_NAME.to_string(),
                status: "ok".to_string(),
                source,
                generation: 1,
                allow_mutations: true,
                database_id: Some("/db/a.redb".to_string()),
            })
        };
        for (source, daemon_is_live, is_reused) in [
            (DataSourceKind::DaemonIpc, true, true),
            (DataSourceKind::DaemonIpc, false, false),
            (DataSourceKind::OfflineDatabase, true, false),
            (DataSourceKind::OfflineDatabase, false, true),
            (DataSourceKind::EmbeddedDaemon, true, true),
            // The dashboard answers from inside the daemon, so that daemon runs.
            (DataSourceKind::EmbeddedDaemon, false, true),
        ] {
            let decision = evaluate_server_reuse(health(source), "/db/a.redb", true, daemon_is_live, "http://a");
            assert_eq!(
                matches!(decision, ReuseDecision::ReuseExisting(_)),
                is_reused,
                "{source:?} {daemon_is_live}"
            );
        }
    }

    #[test]
    fn the_reason_of_a_refusal_has_no_command_line_advice() {
        let decision = evaluate_server_reuse(ServerProbe::OtherListener, "/db/a.redb", true, false, "http://[::1]:1");
        let ReuseDecision::Incompatible { reason, advice } = decision else {
            panic!("an unrelated listener must not be reused");
        };
        assert!(!reason.contains("--port"), "{reason}");
        assert!(advice.contains("--port"), "{advice}");
    }
}

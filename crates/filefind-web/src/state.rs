//! Shared Axum application state, bound-authority validation, CSRF/Origin guards, and path display mapping.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use filefind_common::{PathMapping, build_path_mappings, resolve_unc_to_mapped_path};
use tokio::sync::watch;

use crate::errors::ApiError;
use crate::source::WebDataSource;

/// HTTP header name carrying the per-process CSRF token on `POST` requests.
pub const CSRF_HEADER_NAME: &str = "x-filefind-token";
/// HTTP header name with the relation between the page that makes a request and this server, set by browsers.
const FETCH_SITE_HEADER_NAME: &str = "sec-fetch-site";
/// Default polling interval for Server-Sent Events status updates.
pub const DEFAULT_SSE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Fallback counter mixed in only if the OS CSPRNG ever returns an error.
static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Trusted HTTP authority (`Host` and `Origin`) derived from the actual bound socket address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedAuthority {
    /// Allowed lowercase hostnames without brackets or port (e.g. `127.0.0.1`, `::1`, `localhost`).
    allowed_hosts: Vec<String>,
    /// Exact bound TCP port (including resolved ephemeral ports).
    port: u16,
}

/// Shared state passed to every Axum route handler.
#[derive(Clone)]
pub struct AppState {
    /// Active data source (embedded daemon, daemon IPC, or offline database).
    pub source: Arc<WebDataSource>,
    /// Per-process CSRF token embedded into `index.html` and required on all `POST` requests.
    pub csrf_token: Arc<str>,
    /// Whether destructive file mutations (`trash`, `move`) are permitted.
    pub allow_mutations: bool,
    /// Default number of search results per page.
    pub default_page_size: usize,
    /// UNC-to-mapped-drive prefix mappings used to format paths for display.
    pub path_mappings: Arc<HashMap<String, String>>,
    /// Trusted bound authority enforced on every incoming HTTP request.
    pub trusted_authority: Arc<TrustedAuthority>,
    /// Polling interval used by the SSE daemon status stream.
    pub sse_poll_interval: Duration,
    /// Optional shutdown signal closing active SSE streams cleanly during server shutdown.
    pub shutdown_rx: watch::Receiver<bool>,
    /// Sender of the signal of a state that no server shuts down, kept so that its channel stays open.
    pub idle_shutdown_tx: Option<Arc<watch::Sender<bool>>>,
}

/// Axum extractor enforcing valid `X-Filefind-Token` CSRF and trusted `Origin` headers on `POST` routes.
#[derive(Debug, Clone, Copy)]
pub struct CsrfGuard;

/// Axum extractor enforcing both [`CsrfGuard`] and write-enabled mutation policy (`allow_mutations = true`).
#[derive(Debug, Clone, Copy)]
pub struct MutationGuard;

impl TrustedAuthority {
    /// Build a trusted authority from the actual bound [`SocketAddr`] and configured host string.
    #[must_use]
    pub fn from_bound_addr(bound_addr: SocketAddr, configured_host: &str) -> Self {
        let mut allowed_hosts = Vec::new();
        let ip = bound_addr.ip();
        let ip_text = ip.to_string().to_ascii_lowercase();
        if !ip.is_unspecified() {
            push_unique_host(&mut allowed_hosts, &ip_text);
        }
        if ip.is_loopback() {
            push_unique_host(&mut allowed_hosts, "localhost");
        }
        let trimmed_config = configured_host.trim().trim_start_matches('[').trim_end_matches(']');
        if !trimmed_config.is_empty() {
            let is_wildcard = trimmed_config
                .parse::<IpAddr>()
                .is_ok_and(|parsed| parsed.is_unspecified());
            if !is_wildcard {
                push_unique_host(&mut allowed_hosts, &trimmed_config.to_ascii_lowercase());
            }
        }
        if allowed_hosts.is_empty() {
            push_unique_host(&mut allowed_hosts, "127.0.0.1");
            push_unique_host(&mut allowed_hosts, "localhost");
        }
        Self {
            allowed_hosts,
            port: bound_addr.port(),
        }
    }

    /// Build a trusted authority directly from a host string and TCP port.
    #[must_use]
    pub fn from_host_port(host: &str, port: u16) -> Self {
        let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            return Self::from_bound_addr(SocketAddr::new(ip, port), trimmed);
        }
        let mut allowed_hosts = Vec::new();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("localhost") {
            push_unique_host(&mut allowed_hosts, "127.0.0.1");
            push_unique_host(&mut allowed_hosts, "localhost");
        } else {
            push_unique_host(&mut allowed_hosts, &trimmed.to_ascii_lowercase());
        }
        Self { allowed_hosts, port }
    }

    /// Return the exact bound TCP port accepted by this authority.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Return whether a `Host` header (or HTTP/2 `:authority`) matches this bound server authority.
    #[must_use]
    pub fn is_trusted_host(&self, authority: &str) -> bool {
        let Some((host, port)) = parse_authority(authority, Some(80)) else {
            return false;
        };
        port == self.port && self.allowed_hosts.iter().any(|allowed| allowed == &host)
    }

    /// Return whether an `Origin` header matches this bound server authority.
    #[must_use]
    pub fn is_trusted_origin(&self, origin: &str) -> bool {
        let (rest, default_port) = if let Some(rest) = origin.strip_prefix("http://") {
            (rest, 80_u16)
        } else if let Some(rest) = origin.strip_prefix("https://") {
            (rest, 443_u16)
        } else {
            return false;
        };
        if rest.contains('/') || rest.contains('?') || rest.contains('#') {
            return false;
        }
        let Some((host, port)) = parse_authority(rest, Some(default_port)) else {
            return false;
        };
        port == self.port && self.allowed_hosts.iter().any(|allowed| allowed == &host)
    }
}

impl AppState {
    /// Create a new [`AppState`] with a default `127.0.0.1:7878` trusted authority and fresh CSPRNG CSRF token.
    #[must_use]
    pub fn new(
        source: Arc<WebDataSource>,
        allow_mutations: bool,
        default_page_size: usize,
        manual_mappings: &[PathMapping],
    ) -> Self {
        Self::with_authority(
            source,
            allow_mutations,
            default_page_size,
            manual_mappings,
            TrustedAuthority::from_bound_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7878), "127.0.0.1"),
        )
    }

    /// Create a new [`AppState`] bound to an explicit [`TrustedAuthority`].
    #[must_use]
    pub fn with_authority(
        source: Arc<WebDataSource>,
        allow_mutations: bool,
        default_page_size: usize,
        manual_mappings: &[PathMapping],
        trusted_authority: TrustedAuthority,
    ) -> Self {
        let mappings = build_path_mappings(&[], manual_mappings);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Self {
            source,
            csrf_token: Arc::from(generate_csrf_token()),
            allow_mutations,
            default_page_size: default_page_size.clamp(1, 500),
            path_mappings: Arc::new(mappings),
            trusted_authority: Arc::new(trusted_authority),
            sse_poll_interval: DEFAULT_SSE_POLL_INTERVAL,
            shutdown_rx,
            idle_shutdown_tx: Some(Arc::new(shutdown_tx)),
        }
    }

    /// Override the SSE polling interval (used primarily in tests).
    #[must_use]
    pub const fn with_sse_poll_interval(mut self, interval: Duration) -> Self {
        self.sse_poll_interval = interval;
        self
    }

    /// Attach a shutdown watch receiver so open SSE streams exit promptly when the server shuts down.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown_rx: watch::Receiver<bool>) -> Self {
        self.shutdown_rx = shutdown_rx;
        self.idle_shutdown_tx = None;
        self
    }

    /// Map a stored UNC path to its configured mapped drive letter for display,
    /// returning the original path unchanged when no mapping applies.
    #[must_use]
    pub fn display_path(&self, raw_path: &str) -> String {
        resolve_unc_to_mapped_path(raw_path, &self.path_mappings).unwrap_or_else(|| raw_path.to_string())
    }

    /// Validate that the request's `Host` (or URI authority) and optional `Origin` match the bound server authority.
    ///
    /// # Errors
    /// Returns `403 Forbidden` if the `Host` header is missing/untrusted
    /// or if `Origin` does not match the bound server.
    pub fn validate_request_authority(&self, headers: &HeaderMap, uri_authority: Option<&str>) -> Result<(), ApiError> {
        let host_value = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .or(uri_authority)
            .unwrap_or("");
        if !self.trusted_authority.is_trusted_host(host_value) {
            return Err(ApiError::Forbidden(format!(
                "Rejected request for untrusted Host authority '{host_value}'"
            )));
        }

        if let Some(origin_header) = headers.get(header::ORIGIN) {
            let origin = origin_header.to_str().unwrap_or("");
            if !self.trusted_authority.is_trusted_origin(origin) {
                return Err(ApiError::Forbidden(format!(
                    "Rejected cross-origin request from '{origin}'"
                )));
            }
        }

        Ok(())
    }

    /// Validate the `X-Filefind-Token` header and optional `Origin` header on state-changing requests.
    ///
    /// # Errors
    /// Returns a `403 Forbidden` [`ApiError`] if the CSRF token is missing/invalid
    /// or if the request carries an `Origin` header that does not match the trusted bound authority.
    pub fn validate_post_request(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let provided = headers
            .get(CSRF_HEADER_NAME)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), self.csrf_token.as_bytes()) {
            return Err(ApiError::Forbidden(
                "Missing or invalid X-Filefind-Token CSRF header".to_string(),
            ));
        }

        if let Some(origin_header) = headers.get(header::ORIGIN) {
            let origin = origin_header.to_str().unwrap_or("");
            if !self.trusted_authority.is_trusted_origin(origin) {
                return Err(ApiError::Forbidden(format!(
                    "Rejected cross-origin request from '{origin}'"
                )));
            }
        }

        Ok(())
    }

    /// Ensure destructive file mutations are enabled for this server instance.
    ///
    /// # Errors
    /// Returns `403 Forbidden` when the server was started with `--read-only` or `allow_mutations = false`.
    pub fn require_mutations_enabled(&self) -> Result<(), ApiError> {
        if self.allow_mutations {
            Ok(())
        } else {
            Err(ApiError::Forbidden(
                "File mutations are disabled (server is running in read-only mode)".to_string(),
            ))
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "CSRF validation is synchronous, but FromRequestParts requires an async fn"
)]
impl FromRequestParts<AppState> for CsrfGuard {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        state.validate_post_request(&parts.headers)?;
        Ok(Self)
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "CSRF and mutation checks are synchronous, but FromRequestParts requires an async fn"
)]
impl FromRequestParts<AppState> for MutationGuard {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        state.validate_post_request(&parts.headers)?;
        state.require_mutations_enabled()?;
        Ok(Self)
    }
}

/// Refuse a request that the browser marks as made by a page of another site.
///
/// An image or script tag of another site sends no `Origin` header, while `Sec-Fetch-Site` tells where it comes from.
/// Programs other than browsers send no such header and are served.
///
/// # Errors
/// Returns `403 Forbidden` for a request from another site.
pub fn validate_fetch_site(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers
        .get(FETCH_SITE_HEADER_NAME)
        .is_some_and(|value| value.as_bytes() == b"cross-site")
    {
        return Err(ApiError::Forbidden("Rejected cross-site request".to_string()));
    }
    Ok(())
}

/// Append `host` to `hosts` when not already present.
fn push_unique_host(hosts: &mut Vec<String>, host: &str) {
    if !hosts.iter().any(|existing| existing == host) {
        hosts.push(host.to_string());
    }
}

/// Parse an HTTP authority (`host[:port]` or `[ipv6][:port]`) into `(lowercase_host, port)`.
fn parse_authority(raw: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('@')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_whitespace)
    {
        return None;
    }

    if let Some(after_open) = trimmed.strip_prefix('[') {
        let close_index = after_open.find(']')?;
        let host = after_open.get(..close_index)?;
        if host.is_empty() || host.parse::<IpAddr>().is_err() {
            return None;
        }
        let remainder = after_open.get(close_index + 1..)?;
        let port = if remainder.is_empty() {
            default_port?
        } else {
            let port_str = remainder.strip_prefix(':')?;
            if port_str.is_empty() {
                return None;
            }
            port_str.parse::<u16>().ok()?
        };
        return Some((host.to_ascii_lowercase(), port));
    }

    if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if host.is_empty() || host.contains(':') || port_str.is_empty() {
            return None;
        }
        let port = port_str.parse::<u16>().ok()?;
        Some((host.to_ascii_lowercase(), port))
    } else {
        let port = default_port?;
        Some((trimmed.to_ascii_lowercase(), port))
    }
}

/// Generate a 64-character hex CSRF token backed by 256 bits of OS cryptographic randomness.
fn generate_csrf_token() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |duration| duration.as_nanos());
        let pid = std::process::id();
        let seq = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&nanos.to_le_bytes());
        hasher.update(&pid.to_le_bytes());
        hasher.update(&seq.to_le_bytes());
        bytes.copy_from_slice(hasher.finalize().as_bytes());
    }
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Compare two byte slices in constant time with respect to their contents.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&left_byte, &right_byte) in left.iter().zip(right.iter()) {
        diff |= left_byte ^ right_byte;
    }
    diff == 0
}

#[cfg(test)]
mod test_csrf_and_origin {
    use std::net::Ipv6Addr;
    use std::sync::RwLock;

    use axum::http::StatusCode;
    use filefind_common::MemoryIndex;

    use super::*;
    use crate::source::InProcessSource;

    fn test_state(allow_mutations: bool) -> AppState {
        let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
            Arc::new(RwLock::new(MemoryIndex::new())),
            None,
            None,
        )));
        AppState::new(source, allow_mutations, 100, &[])
    }

    #[test]
    fn validates_bound_authority_for_ipv4_ipv6_ephemeral_ports_and_rejects_untrusted_hosts() {
        let ipv4_auth =
            TrustedAuthority::from_bound_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41_234), "127.0.0.1");
        assert!(ipv4_auth.is_trusted_host("127.0.0.1:41234"));
        assert!(ipv4_auth.is_trusted_host("localhost:41234"));
        assert!(!ipv4_auth.is_trusted_host("127.0.0.1:7878"));
        assert!(!ipv4_auth.is_trusted_host("evil.example:41234"));
        assert!(!ipv4_auth.is_trusted_host(""));
        assert!(ipv4_auth.is_trusted_origin("http://127.0.0.1:41234"));
        assert!(ipv4_auth.is_trusted_origin("http://localhost:41234"));
        assert!(!ipv4_auth.is_trusted_origin("http://127.0.0.1:9999"));
        assert!(!ipv4_auth.is_trusted_origin("https://evil.example"));

        let ipv6_auth =
            TrustedAuthority::from_bound_addr(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 52_000), "::1");
        assert!(ipv6_auth.is_trusted_host("[::1]:52000"));
        assert!(ipv6_auth.is_trusted_host("localhost:52000"));
        assert!(!ipv6_auth.is_trusted_host("[::1]:7878"));
        assert!(ipv6_auth.is_trusted_origin("http://[::1]:52000"));
        assert!(!ipv6_auth.is_trusted_origin("http://[::1]:52001"));
    }

    #[test]
    fn rejects_missing_or_wrong_csrf_token_and_untrusted_origins_independent_of_host() {
        let state = test_state(true);
        assert_eq!(state.csrf_token.len(), 64);

        let empty_headers = HeaderMap::new();
        assert_eq!(
            state.validate_post_request(&empty_headers).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );

        let mut wrong_headers = HeaderMap::new();
        wrong_headers.insert(CSRF_HEADER_NAME, "deadbeef".parse().unwrap());
        assert_eq!(
            state.validate_post_request(&wrong_headers).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );

        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(CSRF_HEADER_NAME, state.csrf_token.parse().unwrap());
        valid_headers.insert(header::ORIGIN, "http://127.0.0.1:7878".parse().unwrap());
        valid_headers.insert(header::HOST, "127.0.0.1:7878".parse().unwrap());
        assert!(state.validate_post_request(&valid_headers).is_ok());

        // Even if Host were spoofed to match evil.example, Origin is checked against TrustedAuthority, not Host!
        let mut spoofed_host_origin = HeaderMap::new();
        spoofed_host_origin.insert(CSRF_HEADER_NAME, state.csrf_token.parse().unwrap());
        spoofed_host_origin.insert(header::ORIGIN, "http://evil.example:7878".parse().unwrap());
        spoofed_host_origin.insert(header::HOST, "evil.example:7878".parse().unwrap());
        assert_eq!(
            state.validate_post_request(&spoofed_host_origin).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );

        // Wrong port on loopback Origin must also be rejected!
        let mut wrong_port_origin = HeaderMap::new();
        wrong_port_origin.insert(CSRF_HEADER_NAME, state.csrf_token.parse().unwrap());
        wrong_port_origin.insert(header::ORIGIN, "http://127.0.0.1:9999".parse().unwrap());
        assert_eq!(
            state.validate_post_request(&wrong_port_origin).unwrap_err().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn enforces_read_only_mutation_guard() {
        let read_only = test_state(false);
        assert_eq!(
            read_only.require_mutations_enabled().unwrap_err().status(),
            StatusCode::FORBIDDEN
        );

        let writable = test_state(true);
        assert!(writable.require_mutations_enabled().is_ok());
    }

    #[test]
    fn trusted_authority_handles_wildcard_hosts_non_loopback_ports_and_origin_variants() {
        let wildcard_v4 = TrustedAuthority::from_bound_addr("0.0.0.0:8080".parse().unwrap(), "0.0.0.0");
        assert_eq!(wildcard_v4.port(), 8080);
        assert!(wildcard_v4.is_trusted_host("127.0.0.1:8080"));
        assert!(wildcard_v4.is_trusted_host("localhost:8080"));
        assert!(!wildcard_v4.is_trusted_host("0.0.0.0:8080"));

        let lan = TrustedAuthority::from_bound_addr("192.168.1.25:9090".parse().unwrap(), "mybox.local");
        assert_eq!(lan.port(), 9090);
        assert!(lan.is_trusted_host("192.168.1.25:9090"));
        assert!(lan.is_trusted_host("mybox.local:9090"));
        assert!(!lan.is_trusted_host("localhost:9090"));

        let empty_host = TrustedAuthority::from_host_port("", 80);
        assert_eq!(empty_host.port(), 80);
        assert!(empty_host.is_trusted_host("127.0.0.1"));
        assert!(empty_host.is_trusted_host("localhost"));

        let named_host = TrustedAuthority::from_host_port("files.local", 443);
        assert_eq!(named_host.port(), 443);
        assert!(named_host.is_trusted_origin("https://files.local"));
        assert!(named_host.is_trusted_origin("https://files.local:443"));
        assert!(!named_host.is_trusted_origin("http://files.local"));
        assert!(!named_host.is_trusted_origin("ftp://files.local:443"));
        assert!(!named_host.is_trusted_origin("https://files.local:443/path"));
        assert!(!named_host.is_trusted_origin("https://files.local:443?query=1"));
        assert!(!named_host.is_trusted_origin("https://files.local:443#frag"));
    }

    #[test]
    fn parse_authority_rejects_malformed_inputs_and_parses_valid_hosts() {
        assert_eq!(
            parse_authority("127.0.0.1:7878", None),
            Some(("127.0.0.1".to_string(), 7878))
        );
        assert_eq!(parse_authority("[::1]:7878", None), Some(("::1".to_string(), 7878)));
        assert_eq!(parse_authority("[::1]", Some(80)), Some(("::1".to_string(), 80)));

        for invalid in [
            "",
            "user@127.0.0.1:7878",
            "127.0.0.1/path",
            "127.0.0.1\\path",
            "127.0.0.1 :7878",
            "[]:7878",
            "[not-an-ip]:7878",
            "[::1]:",
            ":7878",
            "a:b:7878",
            "127.0.0.1:",
        ] {
            assert_eq!(
                parse_authority(invalid, Some(80)),
                None,
                "expected None for {invalid:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_security_extractors {
    use std::sync::RwLock;

    use axum::RequestPartsExt;
    use axum::http::{Request, StatusCode};
    use filefind_common::MemoryIndex;

    use super::*;
    use crate::source::InProcessSource;

    fn test_state(allow_mutations: bool) -> AppState {
        let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
            Arc::new(RwLock::new(MemoryIndex::new())),
            None,
            None,
        )));
        AppState::new(source, allow_mutations, 100, &[])
    }

    #[tokio::test]
    async fn csrf_guard_accepts_valid_token_and_rejects_missing_wrong_or_cross_origin() {
        let state = test_state(true);

        let (mut missing_parts, ()) = Request::builder()
            .uri("/api/index/refresh")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            missing_parts
                .extract_with_state::<CsrfGuard, _>(&state)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let (mut wrong_parts, ()) = Request::builder()
            .uri("/api/index/refresh")
            .header(CSRF_HEADER_NAME, "wrong-token")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            wrong_parts
                .extract_with_state::<CsrfGuard, _>(&state)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let (mut cross_origin_parts, ()) = Request::builder()
            .uri("/api/index/refresh")
            .header(CSRF_HEADER_NAME, state.csrf_token.as_ref())
            .header(header::ORIGIN, "https://evil.example")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            cross_origin_parts
                .extract_with_state::<CsrfGuard, _>(&state)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let (mut valid_parts, ()) = Request::builder()
            .uri("/api/index/refresh")
            .header(CSRF_HEADER_NAME, state.csrf_token.as_ref())
            .header(header::ORIGIN, "http://127.0.0.1:7878")
            .body(())
            .unwrap()
            .into_parts();
        assert!(valid_parts.extract_with_state::<CsrfGuard, _>(&state).await.is_ok());
    }

    #[tokio::test]
    async fn mutation_guard_enforces_both_csrf_and_read_only_mode() {
        let read_only = test_state(false);
        let (mut ro_parts, ()) = Request::builder()
            .uri("/api/files/trash")
            .header(CSRF_HEADER_NAME, read_only.csrf_token.as_ref())
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            ro_parts
                .extract_with_state::<MutationGuard, _>(&read_only)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let writable = test_state(true);
        let (mut missing_csrf_parts, ()) = Request::builder()
            .uri("/api/files/trash")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            missing_csrf_parts
                .extract_with_state::<MutationGuard, _>(&writable)
                .await
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        let (mut valid_parts, ()) = Request::builder()
            .uri("/api/files/trash")
            .header(CSRF_HEADER_NAME, writable.csrf_token.as_ref())
            .body(())
            .unwrap()
            .into_parts();
        assert!(
            valid_parts
                .extract_with_state::<MutationGuard, _>(&writable)
                .await
                .is_ok()
        );
    }
}

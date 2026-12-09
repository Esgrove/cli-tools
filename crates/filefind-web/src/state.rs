//! Shared Axum application state, CSRF/Origin guards, and path display mapping.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use filefind_common::{PathMapping, build_path_mappings, resolve_unc_to_mapped_path};
use serde::Serialize;

use crate::source::WebDataSource;

/// HTTP header name carrying the per-process CSRF token on `POST` requests.
pub const CSRF_HEADER_NAME: &str = "x-filefind-token";

/// Monotonic salt mixed into generated CSRF tokens so concurrent test servers never collide.
static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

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
}

/// Standard JSON error payload returned by API routes.
#[derive(Debug, Clone, Serialize)]
pub struct ApiError {
    /// Human-readable error message.
    pub error: String,
}

impl AppState {
    /// Create a new [`AppState`] with a fresh per-process CSRF token.
    #[must_use]
    pub fn new(
        source: Arc<WebDataSource>,
        allow_mutations: bool,
        default_page_size: usize,
        manual_mappings: &[PathMapping],
    ) -> Self {
        let mappings = build_path_mappings(&[], manual_mappings);
        Self {
            source,
            csrf_token: Arc::from(generate_csrf_token()),
            allow_mutations,
            default_page_size: default_page_size.clamp(1, 500),
            path_mappings: Arc::new(mappings),
        }
    }

    /// Map a stored UNC path to its configured mapped drive letter for display,
    /// returning the original path unchanged when no mapping applies.
    #[must_use]
    pub fn display_path(&self, raw_path: &str) -> String {
        resolve_unc_to_mapped_path(raw_path, &self.path_mappings).unwrap_or_else(|| raw_path.to_string())
    }

    /// Validate the `X-Filefind-Token` header and optional `Origin` header on state-changing requests.
    ///
    /// # Errors
    /// Returns a `403 Forbidden` JSON error response if the CSRF token is missing/invalid
    /// or if the request carries a non-loopback cross-origin `Origin` header.
    pub fn validate_post_request(&self, headers: &HeaderMap) -> Result<(), (StatusCode, Json<ApiError>)> {
        let provided = headers
            .get(CSRF_HEADER_NAME)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), self.csrf_token.as_bytes()) {
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "Missing or invalid X-Filefind-Token CSRF header",
            ));
        }

        if let Some(origin) = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let host = headers
                .get(axum::http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !is_allowed_origin(origin, host) {
                return Err(api_error(
                    StatusCode::FORBIDDEN,
                    format!("Rejected cross-origin request from {origin}"),
                ));
            }
        }

        Ok(())
    }

    /// Ensure destructive file mutations are enabled for this server instance.
    ///
    /// # Errors
    /// Returns `403 Forbidden` when the server was started with `--read-only` or `allow_mutations = false`.
    pub fn require_mutations_enabled(&self) -> Result<(), (StatusCode, Json<ApiError>)> {
        if self.allow_mutations {
            Ok(())
        } else {
            Err(api_error(
                StatusCode::FORBIDDEN,
                "File mutations are disabled (server is running in read-only mode)",
            ))
        }
    }
}

/// Build an Axum JSON error tuple `(StatusCode, Json<ApiError>)`.
pub fn api_error(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<ApiError>) {
    (status, Json(ApiError { error: message.into() }))
}

/// Generate a 32-character hex CSRF token derived from high-resolution time, PID, and a monotonic counter.
fn generate_csrf_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |duration| duration.as_nanos());
    let pid = std::process::id();
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut hasher = blake3::Hasher::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&seq.to_le_bytes());
    let hash = hasher.finalize();
    let hex = hash.to_hex();
    hex.as_str().get(..32).unwrap_or(hex.as_str()).to_string()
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

/// Return whether an HTTP `Origin` header matches the `Host` header or a loopback origin.
fn is_allowed_origin(origin: &str, host: &str) -> bool {
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = authority.split('/').next().unwrap_or("");
    if !host.is_empty() && authority.eq_ignore_ascii_case(host) {
        return true;
    }
    let hostname = authority.strip_prefix('[').map_or_else(
        || authority.split(':').next().unwrap_or(""),
        |bracketed| bracketed.split(']').next().unwrap_or(""),
    );
    matches!(
        hostname.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1"
    )
}

#[cfg(test)]
mod test_csrf_and_origin {
    use super::*;
    use crate::source::InProcessSource;
    use filefind_common::MemoryIndex;
    use std::sync::RwLock;

    fn test_state(allow_mutations: bool) -> AppState {
        let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
            Arc::new(RwLock::new(MemoryIndex::new())),
            None,
            None,
        )));
        AppState::new(source, allow_mutations, 100, &[])
    }

    #[test]
    fn rejects_missing_or_wrong_csrf_token_and_accepts_valid_loopback_request() {
        let state = test_state(true);
        let empty_headers = HeaderMap::new();
        assert_eq!(
            state.validate_post_request(&empty_headers).unwrap_err().0,
            StatusCode::FORBIDDEN
        );

        let mut wrong_headers = HeaderMap::new();
        wrong_headers.insert(CSRF_HEADER_NAME, "deadbeef".parse().unwrap());
        assert_eq!(
            state.validate_post_request(&wrong_headers).unwrap_err().0,
            StatusCode::FORBIDDEN
        );

        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(CSRF_HEADER_NAME, state.csrf_token.parse().unwrap());
        valid_headers.insert(axum::http::header::ORIGIN, "http://127.0.0.1:7878".parse().unwrap());
        valid_headers.insert(axum::http::header::HOST, "127.0.0.1:7878".parse().unwrap());
        assert!(state.validate_post_request(&valid_headers).is_ok());

        let mut cross_origin = HeaderMap::new();
        cross_origin.insert(CSRF_HEADER_NAME, state.csrf_token.parse().unwrap());
        cross_origin.insert(axum::http::header::ORIGIN, "https://evil.example".parse().unwrap());
        cross_origin.insert(axum::http::header::HOST, "127.0.0.1:7878".parse().unwrap());
        assert_eq!(
            state.validate_post_request(&cross_origin).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn enforces_read_only_mutation_guard() {
        let read_only = test_state(false);
        assert_eq!(
            read_only.require_mutations_enabled().unwrap_err().0,
            StatusCode::FORBIDDEN
        );

        let writable = test_state(true);
        assert!(writable.require_mutations_enabled().is_ok());
    }
}

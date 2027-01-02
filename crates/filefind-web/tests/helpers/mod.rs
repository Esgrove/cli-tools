//! Shared in-process HTTP test harness for `filefind-web` integration tests.
//!
//! Drives the Axum router directly via `tower::ServiceExt::oneshot` without binding TCP sockets,
//! providing seeded index fixtures, a mock `DaemonControl`, and CSRF-aware request helpers.

#![allow(dead_code, reason = "each integration test file uses a subset of these helpers")]

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use filefind_common::{DaemonStateInfo, DaemonStatus, FileEntry, IndexedVolume, MemoryIndex, VolumeType};
use filefind_web::{AppState, CSRF_HEADER_NAME, DaemonControl, InProcessSource, WebDataSource, build_router};
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

/// Default `Host` header accepted by [`AppState::new`]'s [`filefind_web::TrustedAuthority`].
pub const DEFAULT_TEST_HOST: &str = "127.0.0.1:7878";

/// Mock [`DaemonControl`] recording every daemon control action triggered via HTTP.
#[derive(Debug, Default)]
pub struct MockDaemonControl {
    /// Number of rescan requests received.
    pub rescan_calls: AtomicUsize,
    /// Number of pause requests received.
    pub pause_calls: AtomicUsize,
    /// Number of resume requests received.
    pub resume_calls: AtomicUsize,
    /// Number of prune requests received.
    pub prune_calls: AtomicUsize,
    /// Number of pending queue drain requests received.
    pub drain_calls: AtomicUsize,
    /// Whether the mock daemon currently reports itself as paused.
    pub is_paused: AtomicBool,
    /// Whether a status request waits, as it does while the daemon syncs its index.
    pub is_status_blocked: AtomicBool,
}

/// In-process test app holding the Axum router, shared state, temporary root, and optional mock daemon.
pub struct TestApp {
    /// Built Axum router matching production wiring.
    pub router: Router,
    /// Shared application state behind the router.
    pub state: AppState,
    /// Temporary directory backing the seeded index entries.
    pub temp_dir: TempDir,
    /// Mock daemon controller when running in embedded daemon mode.
    pub daemon: Option<Arc<MockDaemonControl>>,
}

/// Collected HTTP response parts from an in-process router call.
pub struct TestResponse {
    /// Response HTTP status code.
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Collected response body bytes.
    pub body: Vec<u8>,
}

impl DaemonControl for MockDaemonControl {
    fn get_status(&self) -> DaemonStatus {
        while self.is_status_blocked.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        DaemonStatus {
            state: DaemonStateInfo::Running,
            indexed_files: 3,
            indexed_directories: 3,
            monitored_volumes: 1,
            uptime_seconds: 120,
            is_paused: self.is_paused.load(Ordering::Relaxed),
            index_generation: 7,
            pending_changes: 0,
        }
    }

    fn trigger_rescan(&self) -> Result<()> {
        self.rescan_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn pause(&self) -> Result<()> {
        self.pause_calls.fetch_add(1, Ordering::Relaxed);
        self.is_paused.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn resume(&self) -> Result<()> {
        self.resume_calls.fetch_add(1, Ordering::Relaxed);
        self.is_paused.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn trigger_prune(&self) -> Result<()> {
        self.prune_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn drain_pending_queue(&self) -> Result<()> {
        self.drain_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl TestApp {
    /// Build an offline seeded test app with mutations enabled.
    #[must_use]
    pub fn new() -> Self {
        Self::build(true, false)
    }

    /// Build an offline seeded test app running in read-only mode.
    #[must_use]
    pub fn read_only() -> Self {
        Self::build(false, false)
    }

    /// Build a seeded test app backed by an embedded [`MockDaemonControl`].
    #[must_use]
    pub fn with_daemon() -> Self {
        Self::build(true, true)
    }

    /// Construct a test app with explicit mutation and daemon settings.
    fn build(allow_mutations: bool, with_daemon: bool) -> Self {
        let temp_dir = TempDir::new().expect("create temp dir");
        let memory_index = Arc::new(RwLock::new(build_seeded_index(temp_dir.path())));
        let (source, daemon) = if with_daemon {
            let control = Arc::new(MockDaemonControl::default());
            let embedded = InProcessSource::embedded_daemon(
                memory_index,
                None,
                None,
                Arc::clone(&control) as Arc<dyn DaemonControl>,
            );
            (Arc::new(WebDataSource::InProcess(embedded)), Some(control))
        } else {
            let offline = InProcessSource::from_memory_index(memory_index, None, None);
            (Arc::new(WebDataSource::InProcess(offline)), None)
        };
        let state = AppState::new(source, allow_mutations, 50, &[]);
        let router = build_router(state.clone());
        Self {
            router,
            state,
            temp_dir,
            daemon,
        }
    }

    /// Return the per-instance CSRF token expected by `POST` endpoints.
    #[must_use]
    pub fn csrf_token(&self) -> &str {
        self.state.csrf_token.as_ref()
    }

    /// Send an arbitrary HTTP request through the router.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        send_request(&self.router, request).await
    }

    /// Send a `GET` request to `uri`.
    pub async fn get(&self, uri: &str) -> TestResponse {
        self.send(empty_request(Method::GET, uri)).await
    }

    /// Send a `POST` request without a CSRF header or body.
    pub async fn post(&self, uri: &str) -> TestResponse {
        self.send(empty_request(Method::POST, uri)).await
    }

    /// Send a `POST` request with a valid CSRF header and no body.
    pub async fn post_with_csrf(&self, uri: &str) -> TestResponse {
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, DEFAULT_TEST_HOST)
            .header(CSRF_HEADER_NAME, self.csrf_token())
            .body(Body::empty())
            .expect("request builds");
        self.send(request).await
    }

    /// Send a `POST` request with a valid CSRF header and JSON body.
    pub async fn post_json_with_csrf(&self, uri: &str, body: &Value) -> TestResponse {
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, DEFAULT_TEST_HOST)
            .header(CSRF_HEADER_NAME, self.csrf_token())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds");
        self.send(request).await
    }
}

impl Default for TestApp {
    fn default() -> Self {
        Self::new()
    }
}

impl TestResponse {
    /// Parse the response body as JSON.
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "integration test helper fails fast with response body preview on invalid JSON"
    )]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("body is not JSON ({error}): {}", String::from_utf8_lossy(&self.body)))
    }

    /// Return the response body as UTF-8 text.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("body is valid UTF-8")
    }

    /// Return a response header value as a string.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

/// Build an HTTP request with a trusted `Host` header and an empty body.
#[must_use]
pub fn empty_request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, DEFAULT_TEST_HOST)
        .body(Body::empty())
        .expect("request builds")
}

/// Percent-encode a query parameter value for test URLs.
#[must_use]
pub fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Seed an in-memory index with sample files created under `root`.
#[must_use]
pub fn build_seeded_index(root: &Path) -> MemoryIndex {
    let media_dir = root.join("Media");
    let docs_dir = root.join("Docs");
    let archive_dir = root.join("Archive");
    fs::create_dir_all(&media_dir).expect("create media dir");
    fs::create_dir_all(&docs_dir).expect("create docs dir");
    fs::create_dir_all(&archive_dir).expect("create archive dir");

    let video_path = media_dir.join("holiday.clip.mkv");
    let doc_path = docs_dir.join("notes.pdf");
    let copy_path = archive_dir.join("notes.pdf");
    fs::write(&video_path, vec![1u8; 4096]).expect("write video");
    fs::write(&doc_path, vec![2u8; 1024]).expect("write doc");
    fs::write(&copy_path, vec![2u8; 1024]).expect("write copy");

    let mut index = MemoryIndex::new();
    let volume = IndexedVolume {
        id: Some(1),
        serial_number: "TEST-SER".to_string(),
        label: Some("TestVol".to_string()),
        mount_point: root.to_string_lossy().into_owned(),
        volume_type: VolumeType::Ntfs,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    };
    index.set_volumes(vec![volume]);

    let entries = vec![
        make_dir(1, "Media", &media_dir),
        make_dir(1, "Docs", &docs_dir),
        make_dir(1, "Archive", &archive_dir),
        make_file(1, "holiday.clip.mkv", &video_path, 4096),
        make_file(1, "notes.pdf", &doc_path, 1024),
        make_file(1, "notes.pdf", &copy_path, 1024),
    ];
    index.upsert_files(&entries);
    index
}

/// Build a file entry with an explicit byte size.
#[must_use]
pub fn make_file(volume_id: i64, name: &str, path: &Path, size: u64) -> FileEntry {
    let mut entry = FileEntry::new(volume_id, name.to_string(), path.to_string_lossy().into_owned(), false);
    entry.size = size;
    entry
}

/// Build a directory entry.
#[must_use]
pub fn make_dir(volume_id: i64, name: &str, path: &Path) -> FileEntry {
    FileEntry::new(volume_id, name.to_string(), path.to_string_lossy().into_owned(), true)
}

/// Send one HTTP request through `router` and collect the full response.
pub async fn send_request(router: &Router, request: Request<Body>) -> TestResponse {
    let response = router.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes()
        .to_vec();
    TestResponse { status, headers, body }
}

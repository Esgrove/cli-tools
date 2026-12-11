//! End-to-end HTTP integration tests for the `filefind-web` server.

use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener as StdTcpListener;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[cfg(windows)]
use filefind_common::test_support::PipeDaemon;
#[cfg(any(unix, windows))]
use filefind_common::{DaemonCommand, DaemonResponse, pending_count};
use filefind_common::{Database, FileEntry, IndexScope, IndexedVolume, MemoryIndex, VolumeType};
#[cfg(any(unix, windows))]
use filefind_web::IpcSource;
use filefind_web::actions::{move_indexed_paths, trash_indexed_paths_with};
use filefind_web::{
    AppState, CSRF_HEADER_NAME, DataSourceKind, InProcessSource, IndexSyncStatus, ReuseDecision, ServerProbe,
    WebDataSource, WebServerOptions, check_existing_server, evaluate_server_reuse, probe_existing_server,
    start_web_server,
};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Test daemon control tracking status poll counts and pause state transitions.
struct CountingToggleControl {
    paused: Arc<std::sync::atomic::AtomicBool>,
    poll_count: Arc<std::sync::atomic::AtomicUsize>,
}

/// Test daemon control simulating a paused embedded daemon with a live database handle.
struct PausedControl {
    database: Arc<filefind_common::Database>,
    memory_index: Arc<RwLock<MemoryIndex>>,
}

impl filefind_web::DaemonControl for CountingToggleControl {
    fn get_status(&self) -> filefind_common::DaemonStatus {
        self.poll_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        filefind_common::DaemonStatus {
            state: filefind_common::DaemonStateInfo::Running,
            indexed_files: 1,
            indexed_directories: 0,
            monitored_volumes: 1,
            uptime_seconds: 10,
            is_paused: self.paused.load(std::sync::atomic::Ordering::SeqCst),
            index_generation: 1,
            pending_changes: 0,
        }
    }

    fn trigger_rescan(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn pause(&self) -> anyhow::Result<()> {
        self.paused.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn resume(&self) -> anyhow::Result<()> {
        self.paused.store(false, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn trigger_prune(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn drain_pending_queue(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl filefind_web::DaemonControl for PausedControl {
    fn get_status(&self) -> filefind_common::DaemonStatus {
        let stats = self.memory_index.read().expect("memory index read lock").get_stats();
        filefind_common::DaemonStatus {
            state: filefind_common::DaemonStateInfo::Running,
            indexed_files: stats.total_files,
            indexed_directories: stats.total_directories,
            monitored_volumes: u32::try_from(stats.volume_count).unwrap_or(0),
            uptime_seconds: 10,
            is_paused: true,
            index_generation: self.memory_index.read().expect("memory index read lock").generation(),
            pending_changes: 0,
        }
    }
    fn trigger_rescan(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn pause(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn resume(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn trigger_prune(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn drain_pending_queue(&self) -> anyhow::Result<()> {
        self.sync_before_read();
        Ok(())
    }
    fn sync_before_read(&self) {
        let mut guard = self.memory_index.write().expect("memory index write lock");
        let _ = guard.reload_from_database(&self.database);
    }
}

/// Extract the CSRF token embedded in `<meta name="filefind-csrf" content="...">`.
fn extract_csrf_token(html: &str) -> String {
    let marker = r#"name="filefind-csrf" content=""#;
    let start = html.find(marker).expect("csrf meta tag present") + marker.len();
    let rest = html.get(start..).expect("slice after csrf marker");
    let end = rest.find('"').expect("closing quote");
    rest.get(..end).expect("csrf token slice").to_string()
}

/// Percent-encode a query parameter value for test URLs.
fn encode_query_value(value: &str) -> String {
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

/// Fetch a JSON response body via GET.
async fn get_json(client: &reqwest::Client, url: &str) -> Value {
    let response = client.get(url).send().await.expect("GET request succeeds");
    assert_eq!(response.status(), 200, "GET {url} failed");
    let body = response.text().await.expect("response body text");
    serde_json::from_str(&body).expect("valid JSON response")
}

/// Build a file entry with an explicit size.
fn make_file(volume_id: i64, name: &str, path: &std::path::Path, size: u64) -> FileEntry {
    let mut entry = FileEntry::new(volume_id, name.to_string(), path.to_string_lossy().into_owned(), false);
    entry.size = size;
    entry
}

/// Build a directory entry.
fn make_dir(volume_id: i64, name: &str, path: &std::path::Path) -> FileEntry {
    FileEntry::new(volume_id, name.to_string(), path.to_string_lossy().into_owned(), true)
}

/// Build an in-memory index seeded with sample files under a real temporary directory.
fn build_seeded_source(temp_dir: &TempDir) -> Arc<WebDataSource> {
    let root = temp_dir.path();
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

    let root_str = root.to_string_lossy().into_owned();
    let mut index = MemoryIndex::new();
    let volume = IndexedVolume {
        id: Some(1),
        serial_number: "TEST-SER".to_string(),
        label: Some("TestVol".to_string()),
        mount_point: root_str,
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

    Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
        Arc::new(RwLock::new(index)),
        None,
        Some(root.join("filefind.redb")),
    )))
}

#[tokio::test]
async fn serves_html_assets_health_overview_metrics_explorer_and_search() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);
    let server = start_web_server(
        source,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();

    let base_url = server.url();
    let addr = server.bound_addr();
    let probe_host = addr.ip().to_string();
    let probe_port = addr.port();
    assert!(
        tokio::task::spawn_blocking(move || check_existing_server(&probe_host, probe_port))
            .await
            .unwrap()
    );

    let client = reqwest::Client::new();

    // 1. HTML shell + assets
    let index_resp = client.get(format!("{base_url}/")).send().await.unwrap();
    assert_eq!(index_resp.status(), 200);
    let html = index_resp.text().await.unwrap();
    assert!(html.contains("FILEFIND"));
    let csrf_token = extract_csrf_token(&html);
    assert_ne!(csrf_token, "");

    let theme_css = client
        .get(format!("{base_url}/assets/theme.css"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(theme_css.contains("--background:"));

    // 2. Health & Overview
    let health = get_json(&client, &format!("{base_url}/api/health")).await;
    assert_eq!(health["status"], "ok");

    let overview = get_json(&client, &format!("{base_url}/api/overview")).await;
    assert_eq!(overview["total_files"], 3);
    assert_eq!(overview["total_bytes"], 6144);
    assert!(overview["volume_chart_svg"].as_str().unwrap().contains("<svg"));
    assert!(overview["category_donut_svg"].as_str().unwrap().contains("<svg"));
    assert_eq!(overview["duplicates"]["group_count"], 1);
    assert_eq!(overview["duplicates"]["reclaimable_bytes"], 1024);

    // 3. Metrics endpoints
    let filetypes = get_json(&client, &format!("{base_url}/api/metrics/filetypes?metric=bytes")).await;
    assert!(filetypes["extensions_chart_svg"].as_str().unwrap().contains(".mkv"));

    let distributions = get_json(&client, &format!("{base_url}/api/metrics/distributions?metric=count")).await;
    assert!(distributions["size_histogram_svg"].as_str().unwrap().contains("<svg"));
    assert_eq!(distributions["largest_files"][0]["name"], "holiday.clip.mkv");

    // 4. Explorer endpoint
    let root_param = encode_query_value(&temp.path().to_string_lossy());
    let explorer = get_json(
        &client,
        &format!("{base_url}/api/explorer?path={root_param}&sort=size&dir=desc"),
    )
    .await;
    assert_eq!(explorer["total_size"], 6144);
    assert_eq!(explorer["children"][0]["name"], "Media");
    assert_eq!(explorer["children"][0]["size"], 4096);

    // 5. Search endpoint (including dot/space expansion: "holiday clip" -> matches "holiday.clip.mkv")
    let search = get_json(&client, &format!("{base_url}/api/search?q=holiday%20clip&kind=files")).await;
    assert_eq!(search["total_matches"], 1);
    assert_eq!(search["items"][0]["name"], "holiday.clip.mkv");

    // 6. Refresh requires CSRF token
    let forbidden = client
        .post(format!("{base_url}/api/index/refresh"))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    let refreshed = client
        .post(format!("{base_url}/api/index/refresh"))
        .header(CSRF_HEADER_NAME, &csrf_token)
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), 200);

    server.shutdown().await;
}

#[tokio::test]
async fn move_action_reconciles_index_and_respects_read_only_mode() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);
    let server = start_web_server(
        source,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();

    let base_url = server.url();
    let client = reqwest::Client::new();
    let html = client
        .get(format!("{base_url}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let csrf_token = extract_csrf_token(&html);

    let src_file = temp.path().join("Media").join("holiday.clip.mkv");
    let dest_dir = temp.path().join("Docs");
    let payload = serde_json::json!({
        "paths": [src_file.to_string_lossy()],
        "destination_dir": dest_dir.to_string_lossy(),
        "overwrite": false
    });

    let move_resp = client
        .post(format!("{base_url}/api/files/move"))
        .header(CSRF_HEADER_NAME, &csrf_token)
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(move_resp.status(), 200);
    let body: Value = serde_json::from_str(&move_resp.text().await.unwrap()).unwrap();
    assert_eq!(body["succeeded"], 1);
    assert!(!src_file.exists());
    assert!(dest_dir.join("holiday.clip.mkv").exists());

    // Confirm index reflects the moved file at its new path.
    let search = get_json(&client, &format!("{base_url}/api/search?q=holiday&kind=files")).await;
    assert_eq!(search["total_matches"], 1);
    let moved_path = search["items"][0]["full_path"].as_str().unwrap();
    assert!(moved_path.ends_with("holiday.clip.mkv"));
    assert!(moved_path.contains("Docs"));

    server.shutdown().await;

    // Now start in read-only mode and verify mutations return 403 even with a valid CSRF token.
    let ro_temp = TempDir::new().unwrap();
    let ro_source = build_seeded_source(&ro_temp);
    let ro_server = start_web_server(
        ro_source,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: false,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();
    let ro_url = ro_server.url();
    let ro_html = client
        .get(format!("{ro_url}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let ro_csrf = extract_csrf_token(&ro_html);
    let ro_resp = client
        .post(format!("{ro_url}/api/files/trash"))
        .header(CSRF_HEADER_NAME, &ro_csrf)
        .header("content-type", "application/json")
        .body(serde_json::json!({ "paths": ["anything"] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(ro_resp.status(), 403);
    ro_server.shutdown().await;
}

#[tokio::test]
async fn rejects_non_loopback_bind_by_default() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);
    let result = start_web_server(
        source,
        WebServerOptions {
            host: "0.0.0.0".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn enforces_bound_authority_on_every_route_including_ephemeral_and_ipv6() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);

    // Ephemeral IPv4 server
    let server = start_web_server(
        Arc::clone(&source),
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: false,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();
    let url = server.url();
    let port = server.bound_addr().port();
    let client = reqwest::Client::new();

    // Valid bound authority succeeds on GET / and GET /api/health.
    assert_eq!(
        client.get(format!("{url}/api/health")).send().await.unwrap().status(),
        200
    );
    let html_resp = client
        .get(format!("{url}/"))
        .header("host", format!("localhost:{port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), 200);
    let csrf = extract_csrf_token(&html_resp.text().await.unwrap());

    // Unrelated Host header (DNS rebinding) is rejected on EVERY route, including GET / and GET /api/health.
    for path in ["/", "/api/health"] {
        let status = client
            .get(format!("{url}{path}"))
            .header("host", format!("evil.example:{port}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 403, "expected 403 for untrusted host on {path}");
    }

    // Wrong port on Host header and untrusted Origin are rejected on both GET and POST.
    let wrong_port = if port == 65_535 { 65_534 } else { port + 1 };
    let wrong_host = client
        .get(format!("{url}/api/health"))
        .header("host", format!("127.0.0.1:{wrong_port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_host.status(), 403);

    let bad_origin = client
        .get(format!("{url}/api/overview"))
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), 403);

    let bad_port_post = client
        .post(format!("{url}/api/index/refresh"))
        .header(CSRF_HEADER_NAME, &csrf)
        .header("origin", format!("http://127.0.0.1:{wrong_port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_port_post.status(), 403);

    // Valid authority + missing CSRF -> 403; valid CSRF -> 200 on refresh, 403 on disabled mutation.
    let missing_csrf = client.post(format!("{url}/api/index/refresh")).send().await.unwrap();
    assert_eq!(missing_csrf.status(), 403);

    let ok_refresh = client
        .post(format!("{url}/api/index/refresh"))
        .header(CSRF_HEADER_NAME, &csrf)
        .header("origin", format!("http://127.0.0.1:{port}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_refresh.status(), 200);

    let disabled_trash = client
        .post(format!("{url}/api/files/trash"))
        .header(CSRF_HEADER_NAME, &csrf)
        .header("origin", format!("http://127.0.0.1:{port}"))
        .header("content-type", "application/json")
        .body(serde_json::json!({ "paths": ["anything"] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(disabled_trash.status(), 403);
    server.shutdown().await;
}

#[tokio::test]
async fn enforces_bound_authority_on_ipv6_loopback() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);
    let client = reqwest::Client::new();

    // IPv6 loopback server (skipped only if host has no IPv6 loopback)
    if let Ok(v6_server) = start_web_server(
        source,
        WebServerOptions {
            host: "::1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    {
        let v6_url = v6_server.url();
        let v6_port = v6_server.bound_addr().port();
        assert!(
            tokio::task::spawn_blocking(move || check_existing_server("::1", v6_port))
                .await
                .unwrap()
        );
        assert_eq!(
            client
                .get(format!("{v6_url}/api/health"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            client
                .get(format!("{v6_url}/api/health"))
                .header("host", format!("evil.example:{v6_port}"))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        v6_server.shutdown().await;
    }
}

#[tokio::test]
async fn structured_health_probe_distinguishes_policy_database_and_unrelated_listeners() {
    let temp_a = TempDir::new().unwrap();
    let temp_b = TempDir::new().unwrap();
    let source_a = build_seeded_source(&temp_a);
    let db_id_a = filefind_common::database_identity(&temp_a.path().join("filefind.redb"));
    let db_id_b = filefind_common::database_identity(&temp_b.path().join("filefind.redb"));

    let server = start_web_server(
        source_a,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();
    let port = server.bound_addr().port();
    let url = server.url();

    let probe = tokio::task::spawn_blocking(move || probe_existing_server("127.0.0.1", port))
        .await
        .unwrap();
    let ServerProbe::FilefindWeb(ref health) = probe else {
        panic!("expected FilefindWeb probe, got {probe:?}");
    };
    assert_eq!(health.service, "filefind-web");
    assert_eq!(health.status, "ok");
    assert_eq!(health.source, DataSourceKind::OfflineDatabase);
    assert!(health.allow_mutations);
    assert_eq!(health.database_id.as_deref(), Some(db_id_a.as_str()));

    // Compatible reuse when offline daemon, matching DB, and matching mutation policy.
    assert!(matches!(
        evaluate_server_reuse(probe.clone(), &db_id_a, true, false, &url),
        ReuseDecision::ReuseExisting(_)
    ));
    // Read-only request must never attach to a write-enabled server.
    assert!(matches!(
        evaluate_server_reuse(probe.clone(), &db_id_a, false, false, &url),
        ReuseDecision::Incompatible { .. }
    ));
    // Different DB must be refused.
    assert!(matches!(
        evaluate_server_reuse(probe.clone(), &db_id_b, true, false, &url),
        ReuseDecision::Incompatible { .. }
    ));
    // Offline server must not be presented as live when daemon is running.
    assert!(matches!(
        evaluate_server_reuse(probe, &db_id_a, true, true, &url),
        ReuseDecision::Incompatible { .. }
    ));
    server.shutdown().await;

    // Unrelated HTTP server returning {"status":"ok"} must be reported as OtherListener.
    let other = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let other_port = other.local_addr().unwrap().port();
    let other_thread = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = other.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let body = r#"{"status":"ok"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let other_probe = tokio::task::spawn_blocking(move || probe_existing_server("127.0.0.1", other_port))
        .await
        .unwrap();
    other_thread.join().unwrap();
    assert_eq!(other_probe, ServerProbe::OtherListener);
    assert!(matches!(
        evaluate_server_reuse(other_probe, &db_id_a, true, false, "http://127.0.0.1:0"),
        ReuseDecision::Incompatible { .. }
    ));
    assert_eq!(probe_existing_server("127.0.0.1", 0), ServerProbe::NotRunning);
}

#[test]
fn overwrite_move_with_two_indexed_rows_persists_to_nondefault_db_and_independent_reader() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    let src_file = src_dir.join("report.txt");
    let dst_file = dst_dir.join("report.txt");
    fs::write(&src_file, "new-content").unwrap();
    fs::write(&dst_file, "old-content").unwrap();

    // Explicit non-default database path.
    let db_path = root.join("custom_nondefault_index.redb");
    let db = Database::open(&db_path).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let vol_id = db
        .upsert_volume(&IndexedVolume::new(
            format!("path:{root_str}"),
            root_str.clone(),
            VolumeType::Local,
        ))
        .unwrap();
    db.insert_file(&make_file(vol_id, "report.txt", &src_file, 11)).unwrap();
    db.insert_file(&make_file(vol_id, "report.txt", &dst_file, 11)).unwrap();
    drop(db);

    let scope = IndexScope::new(vec![root_str], Vec::new(), Vec::new());
    let source = Arc::new(WebDataSource::InProcess(
        InProcessSource::open_offline_with_scope(db_path.clone(), scope).unwrap(),
    ));
    let state = AppState::new(source, true, 50, &[]);

    let report = move_indexed_paths(
        &state,
        &[src_file.to_string_lossy().into_owned()],
        &dst_dir.to_string_lossy(),
        true,
    )
    .unwrap();
    assert_eq!(report.succeeded, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(report.index_status, IndexSyncStatus::UpToDate);
    assert_eq!(report.warnings, Vec::<String>::new());
    assert!(!src_file.exists());
    assert_eq!(fs::read_to_string(&dst_file).unwrap(), "new-content");

    // In-memory index has only dst_file (no stale src_file or duplicate).
    assert!(!state.source.contains_path(&src_file.to_string_lossy()).unwrap());
    assert!(state.source.contains_path(&dst_file.to_string_lossy()).unwrap());

    // Independent DB reader after reopen agrees with live memory index.
    let reader = Database::open(&db_path).unwrap();
    assert!(reader.get_file_by_path(&src_file.to_string_lossy()).unwrap().is_none());
    assert!(reader.get_file_by_path(&dst_file.to_string_lossy()).unwrap().is_some());
}

#[test]
fn embedded_mode_reconciles_while_paused_and_mixed_batch_preserves_earlier_successes() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let keep_one = root.join("one.txt");
    let keep_two = root.join("two.txt");
    let unindexed = root.join("unindexed.txt");
    fs::write(&keep_one, "1").unwrap();
    fs::write(&keep_two, "2").unwrap();
    fs::write(&unindexed, "x").unwrap();

    let db_path = root.join("embedded.redb");
    let db = Arc::new(Database::open(&db_path).unwrap());
    let root_str = root.to_string_lossy().into_owned();
    let vol_id = db
        .upsert_volume(&IndexedVolume::new(
            format!("path:{root_str}"),
            root_str.clone(),
            VolumeType::Local,
        ))
        .unwrap();
    db.insert_file(&make_file(vol_id, "one.txt", &keep_one, 1)).unwrap();
    db.insert_file(&make_file(vol_id, "two.txt", &keep_two, 1)).unwrap();

    let memory_index = Arc::new(RwLock::new(MemoryIndex::load_from_database(&db).unwrap()));
    let control = Arc::new(PausedControl {
        database: Arc::clone(&db),
        memory_index: Arc::clone(&memory_index),
    });
    let scope = IndexScope::new(vec![root_str], Vec::new(), Vec::new());
    let source = Arc::new(WebDataSource::InProcess(
        InProcessSource::embedded_daemon(memory_index, Some(Arc::clone(&db)), Some(db_path.clone()), control)
            .with_scope(scope),
    ));
    let state = AppState::new(source, true, 50, &[]);

    // Mixed batch: [indexed, unindexed, indexed] with test trash adapter.
    let report = trash_indexed_paths_with(
        &state,
        &[
            keep_one.to_string_lossy().into_owned(),
            unindexed.to_string_lossy().into_owned(),
            keep_two.to_string_lossy().into_owned(),
        ],
        |path| {
            fs::remove_file(path)?;
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(report.succeeded, 2);
    assert_eq!(report.failed, 1);
    assert_eq!(report.index_status, IndexSyncStatus::UpToDate);
    assert!(!keep_one.exists());
    assert!(!keep_two.exists());
    assert!(unindexed.exists());

    // Reconciled immediately even while paused, and persisted on disk across reopen.
    assert!(!state.source.contains_path(&keep_one.to_string_lossy()).unwrap());
    assert!(!state.source.contains_path(&keep_two.to_string_lossy()).unwrap());
    let reopened = Database::open(&db_path).unwrap();
    assert!(
        reopened
            .get_file_by_path(&keep_one.to_string_lossy())
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .get_file_by_path(&keep_two.to_string_lossy())
            .unwrap()
            .is_none()
    );
}

#[cfg(unix)]
#[test]
fn ipc_exact_path_lookup_handles_reports_with_20_children_pending_drain_and_fails_closed() {
    let runtime_dir = tempfile::Builder::new().prefix("ffw-ipc-").tempdir_in("/tmp").unwrap();
    let root = runtime_dir.path().join("root");
    let reports_dir = root.join("Reports");
    fs::create_dir_all(&reports_dir).unwrap();
    let target_file = reports_dir.join("z_target.txt");
    fs::write(&target_file, "data").unwrap();

    // Seed an index containing Reports + 25 earlier-sorting children so a 20-row substring query would miss Reports.
    let db_path = runtime_dir.path().join("ipc_test.redb");
    let db = Database::open(&db_path).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let vol_id = db
        .upsert_volume(&IndexedVolume::new(
            format!("path:{root_str}"),
            root_str,
            VolumeType::Local,
        ))
        .unwrap();
    db.insert_file(&make_dir(vol_id, "Reports", &reports_dir)).unwrap();
    for idx in 1..=25u32 {
        let child = reports_dir.join(format!("a_{idx:02}.txt"));
        db.insert_file(&make_file(vol_id, &format!("a_{idx:02}.txt"), &child, 10))
            .unwrap();
    }
    db.insert_file(&make_file(vol_id, "z_target.txt", &target_file, 4))
        .unwrap();
    let memory_index = MemoryIndex::load_from_database(&db).unwrap();
    drop(db);

    let socket_path = runtime_dir.path().join("mock.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reject_lookup = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop_flag);
    let reject_thread = Arc::clone(&reject_lookup);

    let server_thread = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                if let Ok(command) = DaemonCommand::read_from(&mut stream) {
                    let response = match command {
                        DaemonCommand::GetFileByPath(path) => {
                            if reject_thread.load(Ordering::Relaxed) {
                                DaemonResponse::Error("unsupported command".to_string())
                            } else {
                                DaemonResponse::FileEntry(memory_index.get_file_by_path(&path))
                            }
                        }
                        DaemonCommand::DrainPendingQueue => DaemonResponse::Error("daemon busy".to_string()),
                        _ => DaemonResponse::Ok,
                    };
                    let _ = response.write_to(&mut stream);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    let source = Arc::new(WebDataSource::Ipc(IpcSource::new(db_path.clone(), Some(socket_path))));
    let state = AppState::new(source, true, 50, &[]);

    // 1. Exact lookup finds `Reports` even with 25 earlier-sorting children.
    assert!(state.source.contains_path(&reports_dir.to_string_lossy()).unwrap());
    assert!(
        !state
            .source
            .contains_path(&reports_dir.join("absent.txt").to_string_lossy())
            .unwrap()
    );

    // 2. When enqueue succeeds but DrainPendingQueue fails, report distinguishes Pending from filesystem failure.
    let report = trash_indexed_paths_with(&state, &[target_file.to_string_lossy().into_owned()], |path| {
        fs::remove_file(path)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(report.succeeded, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(report.index_status, IndexSyncStatus::Pending);
    assert_eq!(report.warnings.len(), 1);
    assert!(!target_file.exists());
    let db_check = Database::open(&db_path).unwrap();
    assert_eq!(pending_count(&db_check).unwrap(), 1);

    // 3. When daemon rejects GetFileByPath (unsupported), file actions fail closed without mutating disk.
    let untouched = reports_dir.join("a_01.txt");
    fs::write(&untouched, "keep").unwrap();
    reject_lookup.store(true, Ordering::Relaxed);
    let err = trash_indexed_paths_with(&state, &[untouched.to_string_lossy().into_owned()], |path| {
        fs::remove_file(path)?;
        Ok(())
    });
    assert!(err.is_err(), "unsupported exact path lookup must fail closed");
    assert!(untouched.exists(), "failed-closed action must not mutate disk");

    stop_flag.store(true, Ordering::Relaxed);
    server_thread.join().unwrap();
}

#[cfg(windows)]
#[test]
fn ipc_exact_path_lookup_over_a_named_pipe_reports_a_pending_drain_and_fails_closed() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("root");
    let reports_dir = root.join("Reports");
    fs::create_dir_all(&reports_dir).unwrap();
    let target_file = reports_dir.join("z_target.txt");
    fs::write(&target_file, "data").unwrap();

    // The index holds Reports and 25 children that sort before the target,
    // so a substring query limited to 20 rows would miss the directory itself.
    let db_path = temp.path().join("ipc_test.redb");
    let db = Database::open(&db_path).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let vol_id = db
        .upsert_volume(&IndexedVolume::new(
            format!("path:{root_str}"),
            root_str,
            VolumeType::Local,
        ))
        .unwrap();
    db.insert_file(&make_dir(vol_id, "Reports", &reports_dir)).unwrap();
    for idx in 1..=25u32 {
        let child = reports_dir.join(format!("a_{idx:02}.txt"));
        db.insert_file(&make_file(vol_id, &format!("a_{idx:02}.txt"), &child, 10))
            .unwrap();
    }
    db.insert_file(&make_file(vol_id, "z_target.txt", &target_file, 4))
        .unwrap();
    let memory_index = MemoryIndex::load_from_database(&db).unwrap();
    drop(db);

    let reject_lookup = Arc::new(AtomicBool::new(false));
    let handler_reject_lookup = Arc::clone(&reject_lookup);
    let daemon = PipeDaemon::start(move |command| match command {
        DaemonCommand::GetFileByPath(path) => {
            if handler_reject_lookup.load(Ordering::Relaxed) {
                DaemonResponse::Error("unsupported command".to_string())
            } else {
                DaemonResponse::FileEntry(memory_index.get_file_by_path(&path))
            }
        }
        DaemonCommand::DrainPendingQueue => DaemonResponse::Error("daemon busy".to_string()),
        _ => DaemonResponse::Ok,
    });

    let source = Arc::new(WebDataSource::Ipc(IpcSource::new(
        db_path.clone(),
        Some(daemon.pipe_path().to_path_buf()),
    )));
    let state = AppState::new(source, true, 50, &[]);

    // The exact lookup finds the directory and reports a missing child as absent.
    assert!(state.source.contains_path(&reports_dir.to_string_lossy()).unwrap());
    assert!(
        !state
            .source
            .contains_path(&reports_dir.join("absent.txt").to_string_lossy())
            .unwrap()
    );

    // The change is queued but the daemon refuses to drain, so the report says pending instead of failed.
    let report = trash_indexed_paths_with(&state, &[target_file.to_string_lossy().into_owned()], |path| {
        fs::remove_file(path)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(report.succeeded, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(report.index_status, IndexSyncStatus::Pending);
    assert_eq!(report.warnings.len(), 1);
    assert!(!target_file.exists());
    let db_check = Database::open(&db_path).unwrap();
    assert_eq!(pending_count(&db_check).unwrap(), 1);

    // A daemon that cannot answer the exact lookup makes the action fail before it touches the disk.
    let untouched = reports_dir.join("a_01.txt");
    fs::write(&untouched, "keep").unwrap();
    reject_lookup.store(true, Ordering::Relaxed);
    let result = trash_indexed_paths_with(&state, &[untouched.to_string_lossy().into_owned()], |path| {
        fs::remove_file(path)?;
        Ok(())
    });
    assert!(result.is_err(), "an unsupported exact path lookup must fail closed");
    assert!(
        untouched.exists(),
        "an action that failed closed must not change the disk"
    );
}

#[tokio::test]
async fn real_browser_smoke_tests_overview_search_pagination_explorer_and_metrics() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let reports_dir = root.join("Reports");
    let media_dir = root.join("Media");
    fs::create_dir_all(&reports_dir).unwrap();
    fs::create_dir_all(&media_dir).unwrap();

    let mut index = MemoryIndex::new();
    let root_str = root.to_string_lossy().into_owned();
    index.upsert_volume(IndexedVolume {
        id: Some(1),
        serial_number: "SMOKE-1".to_string(),
        label: Some("Smoke".to_string()),
        mount_point: root_str,
        volume_type: VolumeType::Local,
        is_online: true,
        last_scan_time: None,
        last_usn: None,
    });

    let mut entries = vec![make_dir(1, "Reports", &reports_dir), make_dir(1, "Media", &media_dir)];
    let solo_path = media_dir.join("solo_needle.pdf");
    fs::write(&solo_path, "needle").unwrap();
    entries.push(make_file(1, "solo_needle.pdf", &solo_path, 2048));
    for idx in 1..=101u32 {
        let name = format!("batch_{idx:03}.txt");
        let file_path = reports_dir.join(&name);
        entries.push(make_file(1, &name, &file_path, u64::from(idx) * 100));
    }
    index.upsert_files(&entries);

    let source = Arc::new(WebDataSource::InProcess(InProcessSource::from_memory_index(
        Arc::new(RwLock::new(index)),
        None,
        Some(root.join("filefind.redb")),
    )));

    let server = start_web_server(
        source,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 100,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();

    let url = server.url();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/tests/browser_smoke.ts");
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("bun")
            .arg("run")
            .arg(&script)
            .arg(&url)
            .output()
    })
    .await
    .unwrap();
    server.shutdown().await;

    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("failed to invoke bun browser smoke test: {error}"),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("No Chrome/Chromium binary found") {
        return;
    }
    assert!(
        output.status.success(),
        "Browser smoke test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        stderr
    );
}

/// Read the next `data:` JSON payload from an open SSE stream.
async fn next_sse_status_event(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .expect("timed out waiting for SSE event")
            .expect("failed reading SSE line");
        assert!(bytes > 0, "SSE stream closed unexpectedly");
        if let Some(payload) = line.strip_prefix("data:") {
            return serde_json::from_str(payload.trim()).expect("invalid SSE JSON payload");
        }
    }
}

#[tokio::test]
async fn sse_publishes_idle_pause_changes_and_stops_polling_after_disconnect() {
    let paused = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicUsize::new(0));
    let control = Arc::new(CountingToggleControl {
        paused: Arc::clone(&paused),
        poll_count: Arc::clone(&poll_count),
    });

    let index = Arc::new(RwLock::new(MemoryIndex::new()));
    let source = Arc::new(WebDataSource::InProcess(InProcessSource::embedded_daemon(
        index, None, None, control,
    )));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let authority = filefind_web::TrustedAuthority::from_bound_addr(addr, "127.0.0.1");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = filefind_web::AppState::with_authority(source, true, 100, &[], authority)
        .with_sse_poll_interval(Duration::from_millis(20))
        .with_shutdown(shutdown_rx);
    let router = filefind_web::build_router(state);

    let mut shutdown_for_server = shutdown_tx.subscribe();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                while !*shutdown_for_server.borrow() {
                    if shutdown_for_server.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .unwrap();
    });

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /api/daemon/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // Read HTTP response headers.
    let mut header_line = String::new();
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    assert!(status_line.contains("200 OK"), "unexpected SSE status: {status_line}");
    loop {
        header_line.clear();
        reader.read_line(&mut header_line).await.unwrap();
        if header_line == "\r\n" || header_line.is_empty() {
            break;
        }
    }

    // 1. Initial event has is_paused = false.
    let first = next_sse_status_event(&mut reader).await;
    assert_eq!(first["is_paused"], false);

    // 2. Flip is_paused -> true while state, generation, file count, and pending count remain idle.
    paused.store(true, Ordering::SeqCst);
    let second = next_sse_status_event(&mut reader).await;
    assert_eq!(second["is_paused"], true);

    // 3. Flip is_paused -> false and confirm resume event is also published.
    paused.store(false, Ordering::SeqCst);
    let third = next_sse_status_event(&mut reader).await;
    assert_eq!(third["is_paused"], false);

    // 4. Disconnect the client while the daemon remains completely idle (no further state changes).
    drop(reader);
    drop(write_half);

    // Give the SSE task a couple of intervals to detect disconnect and exit cleanly.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let polls_after_disconnect = poll_count.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let polls_later = poll_count.load(Ordering::SeqCst);
    assert_eq!(
        polls_later, polls_after_disconnect,
        "SSE task must stop polling promptly once an idle subscriber disconnects"
    );

    let _ = shutdown_tx.send(true);
    server_task.await.unwrap();
}

#[tokio::test]
async fn server_shutdown_closes_open_sse_stream_promptly() {
    let temp = TempDir::new().unwrap();
    let source = build_seeded_source(&temp);
    let server = start_web_server(
        source,
        WebServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            allow_mutations: true,
            default_page_size: 50,
            path_mappings: Vec::new(),
            allow_non_loopback: false,
        },
    )
    .await
    .unwrap();
    let addr = server.bound_addr();

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /api/daemon/events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    stream.write_all(request.as_bytes()).await.unwrap();

    let (read_half, _write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    assert!(status_line.contains("200 OK"), "unexpected SSE status: {status_line}");
    let mut header_line = String::new();
    loop {
        header_line.clear();
        reader.read_line(&mut header_line).await.unwrap();
        if header_line == "\r\n" || header_line.is_empty() {
            break;
        }
    }

    // Confirm the SSE stream is live before initiating shutdown while keeping the client connected.
    let initial = next_sse_status_event(&mut reader).await;
    assert_eq!(initial["state"], "offline");

    tokio::time::timeout(Duration::from_secs(2), server.shutdown())
        .await
        .expect("server.shutdown() must close open SSE streams promptly without hanging");
}

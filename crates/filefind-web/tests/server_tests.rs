//! End-to-end HTTP integration tests for the `filefind-web` server.

use std::fs;
use std::sync::{Arc, RwLock};

use filefind_common::{FileEntry, IndexedVolume, MemoryIndex, VolumeType};
use filefind_web::{
    CSRF_HEADER_NAME, InProcessSource, WebDataSource, WebServerOptions, check_existing_server, start_web_server,
};
use serde_json::Value;
use tempfile::TempDir;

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
            use std::fmt::Write as _;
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
        None,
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

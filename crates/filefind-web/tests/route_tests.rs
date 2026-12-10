//! In-process HTTP route integration tests for `filefind-web`.

mod helpers;

use std::sync::atomic::Ordering;

use axum::http::StatusCode;

use helpers::{TestApp, encode_query_value};

#[tokio::test]
async fn health_and_overview_return_seeded_index_data() {
    let app = TestApp::new();

    let health = app.get("/api/health").await;
    assert_eq!(health.status, StatusCode::OK);
    let health_json = health.json();
    assert_eq!(health_json["status"], "ok");
    assert_eq!(health_json["allow_mutations"], true);

    let overview = app.get("/api/overview").await;
    assert_eq!(overview.status, StatusCode::OK);
    let overview_json = overview.json();
    assert_eq!(overview_json["total_files"], 3);
    assert_eq!(overview_json["total_bytes"], 6144);
    assert_eq!(overview_json["duplicates"]["group_count"], 1);
}

#[tokio::test]
async fn search_and_explorer_return_expected_results() {
    let app = TestApp::new();

    let search = app.get("/api/search?q=holiday%20clip&kind=files").await;
    assert_eq!(search.status, StatusCode::OK);
    let search_json = search.json();
    assert_eq!(search_json["total_matches"], 1);
    assert_eq!(search_json["items"][0]["name"], "holiday.clip.mkv");

    let root_param = encode_query_value(&app.temp_dir.path().to_string_lossy());
    let explorer = app
        .get(&format!("/api/explorer?path={root_param}&sort=size&dir=desc"))
        .await;
    assert_eq!(explorer.status, StatusCode::OK);
    let explorer_json = explorer.json();
    assert_eq!(explorer_json["total_size"], 6144);
    assert_eq!(explorer_json["children"][0]["name"], "Media");
}

#[tokio::test]
async fn daemon_control_routes_dispatch_to_embedded_controller_and_reject_offline() {
    let daemon_app = TestApp::with_daemon();
    let daemon = daemon_app.daemon.as_ref().expect("mock daemon present");

    for (path, expected_message) in [
        ("/api/daemon/rescan", "Rescan requested"),
        ("/api/daemon/pause", "Daemon paused"),
        ("/api/daemon/resume", "Daemon resumed"),
        ("/api/daemon/prune", "Prune requested"),
    ] {
        let response = daemon_app.post_with_csrf(path).await;
        assert_eq!(response.status, StatusCode::OK, "POST {path} failed");
        let body = response.json();
        assert_eq!(body["ok"], true);
        assert_eq!(body["message"], expected_message);
    }

    assert_eq!(daemon.rescan_calls.load(Ordering::Relaxed), 1);
    assert_eq!(daemon.pause_calls.load(Ordering::Relaxed), 1);
    assert_eq!(daemon.resume_calls.load(Ordering::Relaxed), 1);
    assert_eq!(daemon.prune_calls.load(Ordering::Relaxed), 1);

    let refresh = daemon_app.post_with_csrf("/api/index/refresh").await;
    assert_eq!(refresh.status, StatusCode::OK);
    assert_eq!(daemon.drain_calls.load(Ordering::Relaxed), 1);

    let offline_app = TestApp::new();
    let offline_rescan = offline_app.post_with_csrf("/api/daemon/rescan").await;
    assert_eq!(offline_rescan.status, StatusCode::BAD_REQUEST);
    assert!(
        offline_rescan.json()["error"]
            .as_str()
            .expect("error string")
            .contains("offline")
    );
}

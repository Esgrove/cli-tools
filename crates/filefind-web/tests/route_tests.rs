//! In-process HTTP route integration tests for `filefind-web`.

mod helpers;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use filefind_web::CSRF_HEADER_NAME;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use helpers::{DEFAULT_TEST_HOST, TestApp, encode_query_value};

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
async fn embedded_assets_are_served_with_revalidation() {
    let app = TestApp::new();

    for (path, content_type) in [
        ("/assets/theme.css", "text/css; charset=utf-8"),
        ("/assets/app.css", "text/css; charset=utf-8"),
        ("/assets/app.js", "application/javascript; charset=utf-8"),
    ] {
        let response = app.get(path).await;
        assert_eq!(response.status, StatusCode::OK, "{path}");
        assert_eq!(response.header("content-type"), Some(content_type), "{path}");
        assert_eq!(response.header("cache-control"), Some("no-cache"), "{path}");
        assert!(!response.text().is_empty(), "{path}");
    }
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
async fn search_rejects_an_unknown_category() {
    let app = TestApp::new();

    for category in ["videos", "video%20audio"] {
        let response = app.get(&format!("/api/search?category={category}")).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{category}");
        let error = response.json();
        assert!(
            error["error"]
                .as_str()
                .is_some_and(|message| message.contains("category") && message.contains("video, audio")),
            "{error}"
        );
    }
    for category in ["video", "%20Video%20", ""] {
        let response = app.get(&format!("/api/search?category={category}")).await;
        assert_eq!(response.status, StatusCode::OK, "{category}");
    }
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

#[tokio::test]
async fn json_and_query_rejections_return_structured_json_errors() {
    let app = TestApp::new();

    // Malformed JSON syntax -> 400 JSON with JsonSyntaxError code.
    let malformed = Request::builder()
        .method(Method::POST)
        .uri("/api/files/reveal")
        .header(header::HOST, DEFAULT_TEST_HOST)
        .header(CSRF_HEADER_NAME, app.csrf_token())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"path": "broken",}"#))
        .expect("request builds");
    let malformed_resp = app.send(malformed).await;
    assert_eq!(malformed_resp.status, StatusCode::BAD_REQUEST);
    let malformed_json = malformed_resp.json();
    assert_eq!(malformed_json["code"], "JsonSyntaxError");
    assert!(malformed_json["error"].as_str().is_some_and(|msg| !msg.is_empty()));

    // Missing required field -> 422 JSON with JsonDataError code.
    let missing_field_resp = app
        .post_json_with_csrf("/api/files/reveal", &json!({"wrong_field": "x"}))
        .await;
    assert_eq!(missing_field_resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(missing_field_resp.json()["code"], "JsonDataError");

    // Missing Content-Type: application/json -> 415 JSON with MissingJsonContentType code.
    let missing_ct = Request::builder()
        .method(Method::POST)
        .uri("/api/files/reveal")
        .header(header::HOST, DEFAULT_TEST_HOST)
        .header(CSRF_HEADER_NAME, app.csrf_token())
        .body(Body::from(r#"{"path": "a"}"#))
        .expect("request builds");
    let missing_ct_resp = app.send(missing_ct).await;
    assert_eq!(missing_ct_resp.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(missing_ct_resp.json()["code"], "MissingJsonContentType");

    // Invalid numeric query parameter -> 400 JSON with QueryRejection code.
    let bad_query_resp = app.get("/api/search?limit=not-a-number").await;
    assert_eq!(bad_query_resp.status, StatusCode::BAD_REQUEST);
    let bad_query_json = bad_query_resp.json();
    assert_eq!(bad_query_json["code"], "QueryRejection");
    assert!(bad_query_json["error"].as_str().is_some_and(|msg| !msg.is_empty()));
}

#[tokio::test]
async fn every_post_route_rejects_missing_csrf_and_cross_origin_and_read_only_blocks_mutations() {
    let app = TestApp::with_daemon();
    let post_paths = [
        "/api/daemon/rescan",
        "/api/daemon/pause",
        "/api/daemon/resume",
        "/api/daemon/prune",
        "/api/index/refresh",
        "/api/files/reveal",
        "/api/files/trash",
        "/api/files/move",
    ];

    for path in post_paths {
        let missing_csrf = app.post(path).await;
        assert_eq!(
            missing_csrf.status,
            StatusCode::FORBIDDEN,
            "POST {path} without CSRF token should be 403"
        );
        assert_eq!(missing_csrf.json()["code"], "Forbidden");

        let cross_origin = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, DEFAULT_TEST_HOST)
            .header(header::ORIGIN, "https://evil.example")
            .header(CSRF_HEADER_NAME, app.csrf_token())
            .body(Body::empty())
            .expect("request builds");
        let cross_origin_resp = app.send(cross_origin).await;
        assert_eq!(
            cross_origin_resp.status,
            StatusCode::FORBIDDEN,
            "POST {path} with untrusted Origin should be 403"
        );
        assert_eq!(cross_origin_resp.json()["code"], "Forbidden");
    }

    // Read-only mode must reject trash and move with 403 even before parsing the request body.
    let read_only_app = TestApp::read_only();
    for path in ["/api/files/trash", "/api/files/move"] {
        let response = read_only_app.post_with_csrf(path).await;
        assert_eq!(
            response.status,
            StatusCode::FORBIDDEN,
            "POST {path} in read-only mode should be 403"
        );
        assert_eq!(response.json()["code"], "Forbidden");
    }
}

#[tokio::test]
async fn unknown_route_and_unsupported_method_return_json_fallbacks() {
    let app = TestApp::new();

    let not_found = app.get("/api/does-not-exist/secret-probe").await;
    assert_eq!(not_found.status, StatusCode::NOT_FOUND);
    let nf_json = not_found.json();
    assert_eq!(nf_json["code"], "Not Found");
    assert_eq!(nf_json["error"], "Path does not exist");
    assert!(!not_found.text().contains("secret-probe"));

    for (method, path) in [
        (Method::POST, "/api/health"),
        (Method::GET, "/api/daemon/rescan"),
        (Method::DELETE, "/api/overview"),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header::HOST, DEFAULT_TEST_HOST)
            .body(Body::empty())
            .expect("request builds");
        let response = app.send(request).await;
        assert_eq!(
            response.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} {path} should return 405"
        );
        assert_eq!(response.json()["code"], "Method Not Allowed");
    }
}

#[tokio::test]
async fn responses_include_generated_or_echoed_request_id() {
    let app = TestApp::new();

    let generated = app.get("/api/health").await;
    let id = generated.header("x-request-id").expect("generated x-request-id header");
    assert_eq!(id.len(), 32);
    assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));

    let echoed_req = Request::builder()
        .method(Method::GET)
        .uri("/api/health")
        .header(header::HOST, DEFAULT_TEST_HOST)
        .header("x-request-id", "client-trace-42")
        .body(Body::empty())
        .expect("request builds");
    let echoed = app.send(echoed_req).await;
    assert_eq!(echoed.header("x-request-id"), Some("client-trace-42"));

    // Oversized client request id must be replaced with a fresh 32-char hex id.
    let oversized_req = Request::builder()
        .method(Method::GET)
        .uri("/api/does-not-exist")
        .header(header::HOST, DEFAULT_TEST_HOST)
        .header("x-request-id", "x".repeat(129))
        .body(Body::empty())
        .expect("request builds");
    let oversized = app.send(oversized_req).await;
    assert_eq!(oversized.status, StatusCode::NOT_FOUND);
    let replacement = oversized.header("x-request-id").expect("replacement id");
    assert_eq!(replacement.len(), 32);
    assert!(replacement.chars().all(|ch| ch.is_ascii_hexdigit()));
}

#[tokio::test]
async fn every_response_forbids_framing() {
    let app = TestApp::new();
    let untrusted_host = Request::builder()
        .uri("/")
        .header(header::HOST, "evil.example")
        .body(Body::empty())
        .expect("request builds");

    for response in [
        app.get("/").await,
        app.get("/assets/app.js").await,
        app.get("/api/overview").await,
        app.get("/api/does-not-exist").await,
        app.post("/api/files/trash").await,
        app.send(untrusted_host).await,
    ] {
        assert_eq!(response.header("x-frame-options"), Some("DENY"), "{}", response.status);
        assert_eq!(
            response.header("content-security-policy"),
            Some("frame-ancestors 'none'"),
            "{}",
            response.status
        );
    }
}

#[tokio::test]
async fn cross_site_requests_reach_only_the_shell_page() {
    let app = TestApp::new();
    let get = async |uri: &str, fetch_site: Option<&str>| {
        let mut request = Request::builder().uri(uri).header(header::HOST, DEFAULT_TEST_HOST);
        if let Some(fetch_site) = fetch_site {
            request = request.header("sec-fetch-site", fetch_site);
        }
        app.send(request.body(Body::empty()).expect("request builds"))
            .await
            .status
    };

    for uri in ["/api/search?q=notes", "/api/overview", "/api/daemon/events"] {
        assert_eq!(get(uri, Some("cross-site")).await, StatusCode::FORBIDDEN, "{uri}");
    }
    for fetch_site in [Some("same-origin"), Some("none"), None] {
        assert_eq!(
            get("/api/search?q=notes", fetch_site).await,
            StatusCode::OK,
            "{fetch_site:?}"
        );
    }
    assert_eq!(get("/", Some("cross-site")).await, StatusCode::OK);
}

#[tokio::test]
async fn event_stream_of_a_router_without_a_shutdown_signal_delivers_the_status() {
    let app = TestApp::with_daemon();
    let request = helpers::empty_request(Method::GET, "/api/daemon/events");
    let response = app.router.clone().oneshot(request).await.expect("router responds");
    let mut body = response.into_body();

    let frame = tokio::time::timeout(Duration::from_secs(10), body.frame())
        .await
        .expect("the stream sends within the timeout")
        .expect("the stream stays open")
        .expect("the frame has no error");

    let data = frame.into_data().expect("the frame holds data");
    assert!(data.starts_with(b"event: status"), "{data:?}");
}

#[tokio::test]
async fn health_is_answered_while_the_daemon_status_blocks() {
    let app = TestApp::with_daemon();
    let daemon = app.daemon.as_ref().expect("the app has a daemon");
    daemon.is_status_blocked.store(true, Ordering::Relaxed);

    let health = tokio::time::timeout(Duration::from_secs(5), app.get("/api/health")).await;
    daemon.is_status_blocked.store(false, Ordering::Relaxed);

    let health = health.expect("the probe is answered within the timeout");
    assert_eq!(health.status, StatusCode::OK);
    let held_generation = app.get("/api/overview").await.json()["generation"].clone();
    assert_eq!(health.json()["generation"], held_generation);
}

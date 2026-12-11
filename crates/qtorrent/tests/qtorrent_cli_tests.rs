//! Exit status of torrent add runs against a loopback-only `WebUI`.

#[path = "../src/test_server.rs"]
mod test_server;

use std::process::Output;

use cli_tools_common::test_support::TempTree;
use cli_tools_qtorrent::torrent::{Info, Torrent};
use filefind_common::test_support::IndexFixture;
use serde_bytes::ByteBuf;
use test_server::{route, serve, serve_with};
use tokio::process::Command;

/// Run the CLI against the test server with no real user configuration, proxy, pending setup state,
/// or host filefind index.
async fn run(tree: &TempTree, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_qtorrent"))
        .arg(tree.dir("torrents"))
        .args(arguments)
        .env("HOME", tree.dir("home"))
        .env("USERPROFILE", tree.join("home"))
        .env("FILEFIND_DB", tree.join("home/filefind.db"))
        .env("FILEFIND_CONFIG", tree.join("home/filefind.toml"))
        .env("QTORRENT_PENDING_STATE", tree.join("home/qtorrent-pending.json"))
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env("CLI_TOOLS_CONFIG", "")
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .await
        .expect("qtorrent should start and exit")
}

/// Write a distinct single-file torrent without registering a tracker.
fn write_torrent(tree: &TempTree, title: &str) {
    let mut torrent = Torrent::default();
    torrent.info = Info {
        name: Some(format!("{title}.mp4")),
        length: Some(1_000_000),
        piece_length: 262_144,
        pieces: ByteBuf::from(vec![0_u8; 20]),
        ..Info::default()
    };
    tree.file_with(
        &format!("torrents/{title}.torrent"),
        serde_bencode::to_bytes(&torrent).expect("test torrent should serialize"),
    );
}

/// Reply to the normal connection and add requests of the binary.
fn session_routes() -> Vec<test_server::Route> {
    vec![
        route("/api/v2/auth/login", 200, "Ok."),
        route("/api/v2/auth/logout", 200, ""),
        route("/api/v2/app/version", 200, "v5.0.0"),
        route("/api/v2/app/webapiVersion", 200, "2.11.2"),
        route("/api/v2/torrents/info", 200, "[]"),
        route("/api/v2/torrents/add", 415, ""),
    ]
}

/// Run in noninteractive mode with the supplied loopback port.
async fn run_connected(tree: &TempTree, port: u16) -> Output {
    run(
        tree,
        &[
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--username",
            "user",
            "--password",
            "pass",
            "--yes",
        ],
    )
    .await
}

#[tokio::test]
async fn a_rejected_add_exits_unsuccessfully() {
    let tree = TempTree::new();
    write_torrent(&tree, "Film");
    let port = serve(session_routes()).await;
    let output = run_connected(&tree, port).await;

    assert!(String::from_utf8_lossy(&output.stdout).contains("Failed:"));
    assert!(!output.status.success(), "{output:?}");
    assert!(tree.exists("torrents/Film.torrent"));
}

#[tokio::test]
async fn a_mixed_run_with_failures_exits_unsuccessfully() {
    let tree = TempTree::new();
    write_torrent(&tree, "Accepted");
    write_torrent(&tree, "Rejected");
    let port = serve_with(session_routes(), |request| {
        (request.starts_with("POST /api/v2/torrents/add ") && request.contains("Accepted.torrent"))
            .then(|| route("/api/v2/torrents/add", 200, "Ok."))
    })
    .await;
    let output = run_connected(&tree, port).await;

    assert!(!output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Added:") && stdout.contains("Failed:"), "{stdout}");
}

#[tokio::test]
async fn an_offline_preview_with_only_malformed_inputs_exits_unsuccessfully() {
    let tree = TempTree::new();
    tree.file_with("torrents/broken.torrent", "not a torrent");

    let output = run(&tree, &["--offline", "--yes"]).await;

    assert!(String::from_utf8_lossy(&output.stdout).contains("No valid torrents to add"));
    assert!(!output.status.success(), "{output:?}");
}

#[tokio::test]
async fn archiving_added_torrents_updates_an_existing_filefind_index_with_collision_suffix() {
    let tree = TempTree::new();
    write_torrent(&tree, "Movie");
    // Place a different file with the same name in downloaded/ to trigger collision-resolved naming.
    tree.file_with("torrents/downloaded/Movie.torrent", "other torrent bytes");

    let index = IndexFixture::create(
        &tree.join("home/filefind.db"),
        tree.path(),
        &[
            tree.join("torrents/Movie.torrent"),
            tree.join("torrents/downloaded/Movie.torrent"),
        ],
    );

    let port = serve(vec![
        route("/api/v2/auth/login", 200, "Ok."),
        route("/api/v2/auth/logout", 200, ""),
        route("/api/v2/app/version", 200, "v5.0.0"),
        route("/api/v2/app/webapiVersion", 200, "2.11.2"),
        route("/api/v2/torrents/info", 200, "[]"),
        route("/api/v2/torrents/add", 200, "Ok."),
    ])
    .await;

    let output = run_connected(&tree, port).await;
    assert!(output.status.success(), "{output:?}");
    assert!(!tree.exists("torrents/Movie.torrent"));
    assert!(tree.exists("torrents/downloaded/Movie.torrent"));
    assert!(tree.exists("torrents/downloaded/Movie.1.torrent"));
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "torrents/downloaded/Movie.1.torrent",
            "torrents/downloaded/Movie.torrent",
        ]
    );
}

#[tokio::test]
async fn dryrun_and_missing_index_do_not_modify_or_create_the_filefind_index() {
    let tree = TempTree::new();
    write_torrent(&tree, "Preview");
    tree.dir("torrents/downloaded");

    // Without an index database, a real add must not create one.
    let port = serve(vec![
        route("/api/v2/auth/login", 200, "Ok."),
        route("/api/v2/auth/logout", 200, ""),
        route("/api/v2/app/version", 200, "v5.0.0"),
        route("/api/v2/app/webapiVersion", 200, "2.11.2"),
        route("/api/v2/torrents/info", 200, "[]"),
        route("/api/v2/torrents/add", 200, "Ok."),
    ])
    .await;
    let output = run_connected(&tree, port).await;
    assert!(output.status.success(), "{output:?}");
    assert!(!tree.exists("home/filefind.db"));

    // With an existing index, dry-run must leave it untouched.
    let tree_dry = TempTree::new();
    write_torrent(&tree_dry, "Preview");
    tree_dry.dir("torrents/downloaded");
    let index = IndexFixture::create(
        &tree_dry.join("home/filefind.db"),
        tree_dry.path(),
        &[tree_dry.join("torrents/Preview.torrent")],
    );
    let output = run(&tree_dry, &["--offline", "--dryrun", "--yes"]).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(index.pending_change_count(), 0, "a dry run queues nothing");
    assert_eq!(index.indexed_paths(), vec!["torrents/Preview.torrent"]);
}

#[tokio::test]
async fn same_batch_duplicates_produce_one_candidate_in_offline_dryrun_and_add() {
    let tree = TempTree::new();
    write_torrent(&tree, "Alpha");
    let first = tree.join("torrents/Alpha.torrent");
    let second = tree.join("torrents/Beta.torrent");
    std::fs::copy(&first, &second).expect("copy duplicate torrent");
    tree.dir("torrents/downloaded");

    let pending_state = tree.join("home/pending-state.json");
    let offline_output = run(&tree, &["--offline", "--yes"]).await;
    assert!(offline_output.status.success(), "{offline_output:?}");
    let offline_stdout = String::from_utf8_lossy(&offline_output.stdout);
    assert!(
        offline_stdout.contains("OFFLINE 2 torrents, 1 to add, 1 skipped, excluded 0:"),
        "{offline_stdout}"
    );
    assert!(
        offline_stdout.contains("Duplicate of earlier torrent in batch:"),
        "{offline_stdout}"
    );
    assert!(!pending_state.exists());

    let port = serve(vec![
        route("/api/v2/auth/login", 200, "Ok."),
        route("/api/v2/auth/logout", 200, ""),
        route("/api/v2/app/version", 200, "v5.0.0"),
        route("/api/v2/app/webapiVersion", 200, "2.11.2"),
        route("/api/v2/torrents/info", 200, "[]"),
        route("/api/v2/torrents/add", 200, "Ok."),
    ])
    .await;
    let port_text = port.to_string();
    let dryrun_output = run(
        &tree,
        &[
            "-H",
            "127.0.0.1",
            "-P",
            &port_text,
            "-u",
            "user",
            "-w",
            "password",
            "--yes",
            "--dryrun",
        ],
    )
    .await;
    assert!(dryrun_output.status.success(), "{dryrun_output:?}");
    let dryrun_stdout = String::from_utf8_lossy(&dryrun_output.stdout);
    assert!(
        dryrun_stdout.contains("DRYRUN 2 torrents, 1 to add, 1 skipped, excluded 0:"),
        "{dryrun_stdout}"
    );

    let add_output = run_connected(&tree, port).await;
    assert!(add_output.status.success(), "{add_output:?}");
    let add_stdout = String::from_utf8_lossy(&add_output.stdout);
    assert!(add_stdout.contains("Added:    1"), "{add_stdout}");
    assert!(add_stdout.contains("Existing: 1"), "{add_stdout}");
}

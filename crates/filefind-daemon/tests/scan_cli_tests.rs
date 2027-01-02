//! End to end tests of `filefindd scan` next to a running daemon.
//!
//! A mock daemon answers on a pipe of its own and records the commands it gets.
//! The config and the database are private to the test, so the index of the user is never touched.

#![cfg(windows)]

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use cli_tools_common::test_support::TempTree;
use filefind_common::Database;
use filefind_common::ipc::{DaemonCommand, DaemonResponse};
use filefind_common::test_support::{IndexFixture, PipeDaemon};

/// Run `filefindd scan` with `arguments` for a config that indexes "media" below `tree`,
/// next to a mock daemon, and return the output with the names of the commands the daemon got.
fn run_scan(tree: &TempTree, arguments: &[&str]) -> (Output, Vec<String>) {
    let commands = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&commands);
    let daemon = PipeDaemon::start(move |command| {
        received
            .lock()
            .expect("the commands should be recorded")
            .push(format!("{command:?}"));
        match command {
            DaemonCommand::Ping => DaemonResponse::Pong,
            _ => DaemonResponse::Ok,
        }
    });
    tree.file_with(
        "filefind.toml",
        format!("[daemon]\npaths = ['{}']\n", tree.join("media").display()),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_filefindd"))
        .arg("scan")
        .args(arguments)
        .env("FILEFIND_CONFIG", tree.join("filefind.toml"))
        .env("FILEFIND_DB", tree.join("index.redb"))
        .env("FILEFIND_IPC_PATH", daemon.pipe_path())
        .env("NO_COLOR", "1")
        .output()
        .expect("filefindd should start");
    drop(daemon);
    let commands = commands.lock().expect("the commands should be read").clone();
    (output, commands)
}

/// A tree with an index of "media" that does not know the file "media/new.mkv".
fn tree_with_a_new_file() -> TempTree {
    let tree = TempTree::new();
    let indexed = tree.file("media/old.mkv");
    let _ = IndexFixture::create(&tree.join("index.redb"), &tree.join("media"), &[indexed]);
    tree.file("media/new.mkv");
    tree
}

/// The durable revision of the index of `tree`, which every write advances.
fn revision(tree: &TempTree) -> u64 {
    Database::open(&tree.join("index.redb"))
        .expect("the index should open")
        .index_revision()
        .expect("the revision should be read")
}

#[test]
fn scan_is_handed_to_the_running_daemon() {
    let tree = tree_with_a_new_file();
    let before = revision(&tree);
    let inside = tree.join("media").to_string_lossy().into_owned();

    for arguments in [vec![], vec![inside.as_str()]] {
        let (output, commands) = run_scan(&tree, &arguments);

        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(commands, ["Ping", "Rescan"], "{arguments:?}");
        assert_eq!(revision(&tree), before, "{arguments:?}");
    }
}

#[test]
fn scan_that_the_daemon_cannot_do_is_refused() {
    let tree = tree_with_a_new_file();
    tree.file("other/file.txt");
    let before = revision(&tree);
    let outside = tree.join("other").to_string_lossy().into_owned();

    for arguments in [vec!["--force"], vec![outside.as_str()]] {
        let (output, commands) = run_scan(&tree, &arguments);

        assert!(!output.status.success(), "{arguments:?}");
        let message = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(message.contains("filefindd stop"), "{message}");
        assert_eq!(commands, ["Ping"], "{arguments:?}");
        assert_eq!(revision(&tree), before, "{arguments:?}");
    }
}

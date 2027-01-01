//! End to end tests for the confirmation prompts of `filefindd reset` and `filefindd remove`.
//!
//! Each test creates an index with one volume in a temporary directory
//! and runs the compiled binary with an answer on its standard input.
//! The config, the database, and the daemon pipe or socket are private to the test,
//! so the index of the user and a running daemon are never touched.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use cli_tools_common::test_support::TempTree;
use filefind_common::Database;
use filefind_common::test_support::IndexFixture;

/// Create an index at "index.redb" with one volume that covers "media".
fn indexed_tree() -> TempTree {
    let tree = TempTree::new();
    let file = tree.file("media/show/episode.mkv");
    let _ = IndexFixture::create(&tree.join("index.redb"), &tree.join("media"), &[file]);
    tree
}

/// Run `filefindd` against the index of `tree` with `answer` on standard input.
fn run(tree: &TempTree, arguments: &[&str], answer: &str) -> Output {
    let ipc_path = if cfg!(windows) {
        let name = tree.path().to_string_lossy().replace([':', '/', '\\'], "-");
        format!(r"\\.\pipe\filefind-test-confirmation-{name}")
    } else {
        tree.join("daemon.sock").to_string_lossy().into_owned()
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_filefindd"))
        .args(arguments)
        .env("FILEFIND_CONFIG", tree.join("missing.toml"))
        .env("FILEFIND_DB", tree.join("index.redb"))
        .env("FILEFIND_IPC_PATH", ipc_path)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("filefindd should start");
    child
        .stdin
        .take()
        .expect("standard input should be piped")
        .write_all(answer.as_bytes())
        .expect("the answer should be written");
    let output = child.wait_with_output().expect("filefindd should finish");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// Number of volumes in the index of `tree`.
fn volume_count(tree: &TempTree) -> usize {
    Database::open(&tree.join("index.redb"))
        .expect("the index should open")
        .get_all_volumes()
        .expect("the volumes should be read")
        .len()
}

#[test]
fn reset_deletes_the_database_only_after_a_yes() {
    for (answer, is_deleted) in [
        ("y\n", true),
        ("YES\n", true),
        ("yes\n", true),
        ("n\n", false),
        ("\n", false),
        ("", false),
    ] {
        let tree = indexed_tree();
        let output = run(&tree, &["reset"], answer);

        assert_eq!(!tree.exists("index.redb"), is_deleted, "{answer:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Are you sure? [y/N]"), "{text}");
        assert_eq!(text.contains("Aborted"), !is_deleted, "{answer:?}: {text}");
    }
}

#[test]
fn remove_deletes_the_volume_only_after_a_yes() {
    for (answer, remaining) in [("y\n", 0), ("yes\n", 0), ("no\n", 1), ("\n", 1), ("", 1)] {
        let tree = indexed_tree();
        let output = run(&tree, &["remove", &tree.join("media").to_string_lossy()], answer);

        assert_eq!(volume_count(&tree), remaining, "{answer:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(text.contains("Aborted"), remaining == 1, "{answer:?}: {text}");
    }
}

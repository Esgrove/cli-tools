//! End to end tests for the `trackrename` binary on temporary music directories.
//!
//! Each test copies a tagged fixture under a name that does not match its tags into a temporary tree,
//! runs the compiled binary with the force and rename flags, and asserts the files and the filefind index afterwards.
//! The binary runs with an empty `CLI_TOOLS_CONFIG`, so it reads no user config,
//! and keeps its state database inside an empty home directory.
//! The filefind index variables point into the home directory, so no run touches the user's index.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use cli_tools_common::test_support::TempTree;
use filefind_common::test_support::IndexFixture;

/// Fixture with artist and title tags, relative to the crate directory.
const FIXTURE: &str = "tests/files/basic_tags/Basic Tags - Song - 16-44.mp3";

/// Name the fixture is copied to, which does not match its tags.
const UNFORMATTED_NAME: &str = "Music/basic_tags_song.mp3";

/// Name trackrename gives the fixture from its tags.
const FORMATTED_NAME: &str = "Music/Basic Tags - Song (16-44).mp3";

/// Arguments for a run that answers every prompt and renames every file.
const ARGUMENTS: [&str; 2] = ["--force", "--rename"];

/// Build a binary invocation that reads no config and keeps its databases under `home`.
fn trackrename_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trackrename"));
    command
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", home)
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        // Windows resolves the data directory from the known folder API and ignores HOME.
        .env("CLI_TOOLS_DB", state_database_path(home))
        .env("FILEFIND_DB", home.join("filefind.db"))
        .env("FILEFIND_CONFIG", home.join("filefind.toml"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    command
}

/// Run the binary with the given arguments on `root`.
fn run_trackrename(home: &Path, arguments: &[&str], root: &Path) -> Output {
    trackrename_command(home)
        .args(arguments)
        .arg(root)
        .output()
        .expect("the trackrename binary should run")
}

/// Path of the shared `cli-tools.redb` the binary uses under `home`.
fn state_database_path(home: &Path) -> PathBuf {
    home.join(".local/share/cli-tools/cli-tools.redb")
}

/// A tree holding the fixture under its unformatted name.
fn music_tree() -> TempTree {
    let tree = TempTree::new();
    copy_fixture(&tree, UNFORMATTED_NAME);
    tree
}

/// Copy the tagged fixture to `relative` inside `tree`.
fn copy_fixture(tree: &TempTree, relative: &str) {
    let destination = tree.file(relative);
    fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE), destination).expect("the fixture should be copied");
}

/// Standard output as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Assert that the process exited successfully, showing its output otherwise.
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "trackrename should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn renames_move_the_entries_of_an_existing_filefind_index() {
    let tree = music_tree();
    tree.file_with("Music/notes.txt", "unrelated");
    let home = TempTree::new();
    let indexed = ["Music", UNFORMATTED_NAME, "Music/notes.txt"].map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert!(tree.exists(FORMATTED_NAME));
    assert!(!tree.exists(UNFORMATTED_NAME));
    assert_eq!(index.pending_change_count(), 1, "the run should queue its rename");
    assert_eq!(index.indexed_paths(), vec!["Music", FORMATTED_NAME, "Music/notes.txt"]);
}

#[test]
fn renames_without_an_index_create_no_index() {
    let tree = music_tree();
    let home = TempTree::new();

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert!(tree.exists(FORMATTED_NAME));
    assert!(!home.join("filefind.db").exists(), "the run should not create an index");
}

#[test]
fn print_only_renames_nothing_and_queues_nothing() {
    let tree = music_tree();
    let home = TempTree::new();
    let indexed = ["Music", UNFORMATTED_NAME].map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let output = run_trackrename(home.path(), &["--rename", "--print"], &tree.join("Music"));

    assert_success(&output);
    assert!(stdout(&output).contains("Basic Tags - Song (16-44).mp3"));
    assert!(tree.exists(UNFORMATTED_NAME));
    assert!(!tree.exists(FORMATTED_NAME));
    assert_eq!(index.pending_change_count(), 0);
}

#[test]
fn existing_target_is_kept_without_overwrite() {
    let tree = music_tree();
    let home = TempTree::new();
    copy_fixture(&tree, FORMATTED_NAME);
    let indexed = ["Music", UNFORMATTED_NAME, FORMATTED_NAME].map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert!(stdout(&output).contains("Duplicate:"));
    assert!(tree.exists(UNFORMATTED_NAME));
    assert!(tree.exists(FORMATTED_NAME));
    assert_eq!(index.pending_change_count(), 0);
    assert_eq!(index.indexed_paths(), vec!["Music", FORMATTED_NAME, UNFORMATTED_NAME]);
}

#[test]
fn overwrite_replaces_the_existing_target_in_the_index() {
    let tree = music_tree();
    let home = TempTree::new();
    tree.file_with(FORMATTED_NAME, "existing");
    let indexed = ["Music", UNFORMATTED_NAME, FORMATTED_NAME].map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let mut arguments = ARGUMENTS.to_vec();
    arguments.push("--overwrite");
    let output = run_trackrename(home.path(), &arguments, &tree.join("Music"));

    assert_success(&output);
    assert!(!tree.exists(UNFORMATTED_NAME));
    assert_ne!(
        fs::read(tree.join(FORMATTED_NAME)).expect("the target should exist"),
        b"existing"
    );
    assert_eq!(index.indexed_paths(), vec!["Music", FORMATTED_NAME]);
}

#[test]
fn unchanged_tracks_are_skipped_through_the_shared_state_database() {
    let tree = music_tree();
    let home = TempTree::new();

    let first = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));
    assert_success(&first);
    assert!(
        state_database_path(home.path()).is_file(),
        "the state should be stored in cli-tools.redb"
    );

    let second = run_trackrename(home.path(), &["--force", "--verbose"], &tree.join("Music"));
    assert_success(&second);
    assert!(
        stdout(&second).contains("0 new tracks added, 1 existing tracks updated"),
        "the second run should find the stored state\n{}",
        stdout(&second)
    );
    assert!(!stdout(&second).contains("Rename file:"));
    assert!(tree.exists(FORMATTED_NAME));
}

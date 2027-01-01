//! End to end tests for the `crateprint` binary on temporary Serato crate files.
//!
//! Crates are copied from `tests/files/TEST.crate` or written with the library's `SeratoCrate` into a temporary tree,
//! and the binary runs on them with colors turned off.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use cli_tools_common::test_support::TempTree;
use track_rename::serato::serato_crate::SeratoCrate;

/// Serato crate fixture relative to the crate directory.
const CRATE_FIXTURE: &str = "tests/files/TEST.crate";

/// Run the binary with the given arguments, reading no user config.
fn run_crateprint(arguments: &[&str], path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_crateprint"))
        .args(arguments)
        .arg(path)
        .env("CLI_TOOLS_CONFIG", "")
        // An empty value turns the user's Serato directory off, so a run without a path reads none of it.
        .env("CLI_TOOLS_SERATO_SUBCRATES", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("the crateprint binary should run")
}

/// Path of the crate fixture.
fn crate_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(CRATE_FIXTURE)
}

/// Standard output as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Standard error as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Assert that the process exited successfully, showing its output otherwise.
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "crateprint should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

#[test]
fn prints_the_tracks_and_columns_of_a_crate_file() {
    let output = run_crateprint(&["--tracks", "--verbose"], &crate_fixture());

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("TEST: 5 tracks"), "{text}");
    assert!(text.contains("Version: 1.0/Serato ScratchLive Crate"), "{text}");
    assert!(text.contains("song (width: 250)"), "{text}");
    assert!(text.contains("Samba Swat.mp3"), "{text}");
}

#[test]
fn prints_only_the_summary_without_flags() {
    let output = run_crateprint(&[], &crate_fixture());

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("TEST: 5 tracks"), "{text}");
    assert!(!text.contains("Version:"), "{text}");
    assert!(!text.contains("Samba Swat.mp3"), "{text}");
}

#[test]
fn lists_every_crate_in_a_directory_in_sorted_order() {
    let tree = TempTree::new();
    let mut first = SeratoCrate::new("Alpha");
    first.add_track(PathBuf::from("/Music/Alpha Song.mp3"));
    first
        .write_to_directory(tree.path())
        .expect("the first crate should be written");
    SeratoCrate::new("Parent%%Child")
        .write_to_directory(tree.path())
        .expect("the nested crate should be written");
    tree.file_with("notes.txt", "unrelated");

    let output = run_crateprint(&["--tracks"], tree.path());

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Found 2 crate files"), "{text}");
    let alpha = text.find("Alpha: 1 track").expect("the first crate should be printed");
    let nested = text.find("(no tracks)").expect("the empty crate should be printed");
    assert!(alpha < nested, "the crates should be sorted\n{text}");
    assert!(text.contains("Alpha Song.mp3"), "{text}");
}

#[test]
fn reports_a_truncated_crate_and_keeps_printing_the_others() {
    let tree = TempTree::new();
    let bytes = fs::read(crate_fixture()).expect("the fixture should be read");
    tree.file_with("Broken.crate", bytes.get(..20).expect("the fixture should be longer"));
    fs::copy(crate_fixture(), tree.join("TEST.crate")).expect("the fixture should be copied");

    let output = run_crateprint(&[], tree.path());

    assert_success(&output);
    assert!(stdout(&output).contains("TEST: 5 tracks"), "{}", stdout(&output));
    assert!(stderr(&output).contains("Failed to parse"), "{}", stderr(&output));
}

#[test]
fn truncated_crate_file_fails() {
    let tree = TempTree::new();
    let bytes = fs::read(crate_fixture()).expect("the fixture should be read");
    let broken = tree.file_with("Broken.crate", bytes.get(..20).expect("the fixture should be longer"));

    let output = run_crateprint(&[], &broken);

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Failed to parse crate file"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn directory_without_crates_prints_a_notice() {
    let tree = TempTree::new();
    tree.file_with("notes.txt", "unrelated");

    let output = run_crateprint(&[], tree.path());

    assert_success(&output);
    assert!(
        stdout(&output).contains("No .crate files found."),
        "{}",
        stdout(&output)
    );
}

#[test]
fn spaces_around_a_path_are_ignored() {
    let path = format!(" {} ", crate_fixture().display());

    let output = run_crateprint(&[], Path::new(&path));

    assert_success(&output);
    assert!(stdout(&output).contains("TEST: 5 tracks"), "{}", stdout(&output));
}

#[test]
fn the_completion_command_accepts_verbose_after_it() {
    let output = run_crateprint(&["completion", "--verbose"], Path::new("bash"));

    assert_success(&output);
    assert!(stdout(&output).contains("_crateprint()"), "{}", stdout(&output));
}

#[test]
fn missing_path_fails() {
    let tree = TempTree::new();

    let output = run_crateprint(&[], &tree.join("missing"));

    assert!(!output.status.success());
    assert!(stderr(&output).contains("does not exist"), "{}", stderr(&output));
}

#[test]
fn without_a_path_the_subcrates_directory_from_the_environment_is_listed() {
    let tree = TempTree::new();
    fs::copy(crate_fixture(), tree.join("TEST.crate")).expect("the fixture should be copied");

    let output = Command::new(env!("CARGO_BIN_EXE_crateprint"))
        .env("CLI_TOOLS_CONFIG", "")
        .env("CLI_TOOLS_SERATO_SUBCRATES", tree.path())
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("the crateprint binary should run");

    assert_success(&output);
    assert!(stdout(&output).contains("TEST: 5 tracks"), "{}", stdout(&output));
}

#[test]
fn without_a_path_an_empty_subcrates_override_fails() {
    let output = Command::new(env!("CARGO_BIN_EXE_crateprint"))
        .env("CLI_TOOLS_CONFIG", "")
        .env("CLI_TOOLS_SERATO_SUBCRATES", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("the crateprint binary should run");

    assert!(!output.status.success());
    assert!(stderr(&output).contains("turned off"), "{}", stderr(&output));
}

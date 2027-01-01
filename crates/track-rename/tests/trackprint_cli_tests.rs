//! End to end tests for the `trackprint` binary on temporary copies of the audio fixtures.
//!
//! Each test copies fixtures from `tests/files` into a temporary tree,
//! runs the compiled binary on it with colors turned off, and checks its output and exit status.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use cli_tools_common::test_support::TempTree;

/// Fixture directory relative to the crate directory.
const FIXTURES: &str = "tests/files";

/// Fixture formats that every fixture directory holds.
const EXTENSIONS: [&str; 4] = ["aif", "flac", "m4a", "mp3"];

/// Run the binary with the given arguments, reading no user config.
fn run_trackprint(arguments: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_trackprint"))
        .args(arguments)
        .env("CLI_TOOLS_CONFIG", "")
        .env("CLI_TOOLS_SERATO_SUBCRATES", "")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("the trackprint binary should run")
}

/// Copy the fixture with the given directory, base name, and extension to `relative` inside `tree`.
fn copy_fixture(tree: &TempTree, fixture_directory: &str, base_name: &str, extension: &str, relative: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(fixture_directory)
        .join(format!("{base_name}.{extension}"));
    fs::copy(source, tree.file(relative)).expect("the fixture should be copied");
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
        "trackprint should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

#[test]
fn prints_the_tags_of_every_format_in_nested_directories() {
    let tree = TempTree::new();
    for (index, extension) in EXTENSIONS.iter().enumerate() {
        let relative = format!("Music/Level {index}/Nested/track.{extension}");
        copy_fixture(&tree, "basic_tags", "Basic Tags - Song - 16-44", extension, &relative);
    }

    let output = run_trackprint(&[&tree.join("Music")]);

    assert_success(&output);
    let text = stdout(&output);
    for extension in EXTENSIONS {
        assert!(
            text.contains(&format!("track.{extension}")),
            "missing {extension} in\n{text}"
        );
    }
    for header in ["Tags (ID3v2", "Tags (FLAC/Vorbis)", "Tags (MP4/iTunes)"] {
        assert!(text.contains(header), "missing {header} in\n{text}");
    }
    assert!(text.matches("Basic Tags").count() >= EXTENSIONS.len(), "{text}");
}

#[test]
fn prints_serato_tags_of_an_analysed_track() {
    let tree = TempTree::new();
    copy_fixture(
        &tree,
        "extended_tags",
        "Extended Tags - Song - 16-44",
        "mp3",
        "Serato.mp3",
    );

    let output = run_trackprint(&[&tree.join("Serato.mp3")]);

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("TBPM: 120"), "{text}");
    assert!(text.contains("TXXX: SERATO_PLAYCOUNT: 1"), "{text}");
    assert!(text.contains("Serato tags:"), "{text}");
    assert!(text.contains("SeratoAutotags: BPM: 120.000"), "{text}");
    assert!(text.contains("SeratoAnalysis: Version 2.1"), "{text}");
    assert!(text.contains("SeratoOverview:"), "{text}");
}

#[test]
fn reports_untagged_zero_size_and_unsupported_files() {
    let tree = TempTree::new();
    copy_fixture(&tree, "no_tags", "No Tags - Song - 16-44", "mp3", "Untagged.mp3");
    tree.file("Placeholder.mp3");
    tree.file_with("Recording.wav", "not audio");
    tree.file_with("notes.txt", "unrelated");

    let output = run_trackprint(&[tree.path()]);

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Empty tags"), "{text}");
    assert!(
        stderr(&output).contains("Skipping zero-size file"),
        "{}",
        stderr(&output)
    );
    assert!(
        text.contains("WAV file should be converted to a supported format"),
        "{text}"
    );
    assert!(!text.contains("notes.txt"), "{text}");
}

#[test]
fn prints_several_paths_in_sorted_order() {
    let tree = TempTree::new();
    copy_fixture(&tree, "basic_tags", "Basic Tags - Song - 16-44", "mp3", "B/Second.mp3");
    copy_fixture(&tree, "basic_tags", "Basic Tags - Song - 16-44", "flac", "A/First.flac");

    let output = run_trackprint(&[&tree.join("B/Second.mp3"), &tree.join("A")]);

    assert_success(&output);
    let text = stdout(&output);
    let first = text.find("First.flac").expect("the FLAC file should be printed");
    let second = text.find("Second.mp3").expect("the MP3 file should be printed");
    assert!(first < second, "the tracks should be sorted\n{text}");
}

#[test]
fn a_path_given_twice_is_printed_once() {
    let tree = TempTree::new();
    copy_fixture(
        &tree,
        "basic_tags",
        "Basic Tags - Song - 16-44",
        "mp3",
        "Music/track.mp3",
    );
    let directory = tree.join("Music");

    let output = run_trackprint(&[&directory, &directory.join("..").join("Music"), &directory]);

    assert_success(&output);
    let text = stdout(&output);
    assert_eq!(text.matches("track.mp3").count(), 1, "{text}");
}

#[test]
fn spaces_around_a_path_are_ignored() {
    let tree = TempTree::new();
    copy_fixture(
        &tree,
        "basic_tags",
        "Basic Tags - Song - 16-44",
        "mp3",
        "Music/track.mp3",
    );

    let output = run_trackprint(&[Path::new(&format!(" {} ", tree.join("Music").display()))]);

    assert_success(&output);
    assert!(stdout(&output).contains("track.mp3"), "{}", stdout(&output));
}

#[test]
fn the_completion_command_accepts_verbose_after_it() {
    let output = run_trackprint(&["completion", "bash", "--verbose"].map(Path::new));

    assert_success(&output);
    assert!(stdout(&output).contains("_trackprint()"), "{}", stdout(&output));
}

#[test]
fn hidden_files_are_not_printed() {
    let tree = TempTree::new();
    copy_fixture(&tree, "basic_tags", "Basic Tags - Song - 16-44", "mp3", ".hidden.mp3");
    copy_fixture(&tree, "basic_tags", "Basic Tags - Song - 16-44", "mp3", "visible.mp3");

    let output = run_trackprint(&[tree.path()]);

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("visible.mp3"), "{text}");
    assert!(!text.contains(".hidden.mp3"), "{text}");
}

#[test]
fn missing_path_fails() {
    let tree = TempTree::new();

    let output = run_trackprint(&[&tree.join("missing")]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("does not exist"), "{}", stderr(&output));
}

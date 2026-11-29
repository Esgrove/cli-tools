//! Exit status of resolution labeling runs with an isolated `ffprobe`.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::{TempTree, fake_tool};
use filefind_common::test_support::IndexFixture;

/// Run the CLI with a fake probe and no user configuration.
fn run(tree: &TempTree, input: &Path) -> Output {
    fake_tool(
        &tree.dir("bin"),
        "ffprobe",
        r"#!/bin/sh
for argument; do input=$argument; done
case $input in
    *[/\\]bad.mp4) echo 'test probe failure' >&2; exit 1;;
    *) printf 'width=1920\nheight=1080\n';;
esac
",
    );
    isolated_vres(tree, input).output().expect("vres should start and exit")
}

/// A vres command for `input` with only the tree's "bin" directory on `PATH` and no user configuration.
fn isolated_vres(tree: &TempTree, input: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vres"));
    command
        .arg(input)
        .env("PATH", tree.dir("bin"))
        .env("HOME", tree.dir("home"))
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        // Windows resolves the data directory from the known folder API and ignores HOME.
        .env("CLI_TOOLS_DB", tree.join("home/cli-tools.db"))
        .env("FILEFIND_DB", tree.join("home/filefind.db"))
        .env("FILEFIND_CONFIG", tree.join("home/filefind.toml"))
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME");
    command
}

#[test]
fn a_missing_ffprobe_stops_the_run_before_any_work() {
    let tree = TempTree::with_entries(&["videos/movie.mp4", "videos/small.mp4"]);

    let output = isolated_vres(&tree, &tree.join("videos"))
        .arg("--delete")
        .output()
        .expect("vres should start and exit");

    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ffprobe not found"),
        "{output:?}"
    );
    assert_eq!(tree.files(), ["videos/movie.mp4", "videos/small.mp4"]);
}

/// A batch file is found by a `PATH` lookup, but Windows only starts an `.exe` by name.
#[cfg(windows)]
#[test]
fn an_ffprobe_batch_file_does_not_count_as_ffprobe() {
    let tree = TempTree::with_entries(&["videos/movie.mp4"]);
    tree.file_with("bin/ffprobe.cmd", "@echo width=1920& echo height=1080\r\n");

    let output = isolated_vres(&tree, &tree.join("videos"))
        .output()
        .expect("vres should start and exit");

    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ffprobe not found"),
        "{output:?}"
    );
}

#[test]
fn an_unreadable_single_file_fails() {
    let tree = TempTree::with_entries(&["videos/bad.mp4"]);
    let output = run(&tree, &tree.join("videos/bad.mp4"));

    assert!(String::from_utf8_lossy(&output.stderr).contains("test probe failure"));
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn unreadable_files_in_a_directory_are_reported_without_failing() {
    let tree = TempTree::with_entries(&["videos/bad.mp4", "videos/skipped.1080p.mp4"]);
    let output = run(&tree, &tree.join("videos"));

    assert!(String::from_utf8_lossy(&output.stderr).contains("test probe failure"));
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn all_renames_fail() {
    let tree = TempTree::with_entries(&["videos/blocked.mp4", "videos/blocked.1080p.mp4"]);
    let output = run(&tree, &tree.join("videos"));

    assert!(String::from_utf8_lossy(&output.stdout).contains("Renamed 0 files"));
    assert!(!output.status.success(), "{output:?}");
    assert!(tree.exists("videos/blocked.mp4"));
}

#[test]
fn up_to_date_files_and_partially_successful_runs_succeed() {
    let tree = TempTree::with_entries(&["videos/skipped.1080p.mp4"]);
    assert!(run(&tree, &tree.join("videos/skipped.1080p.mp4")).status.success());
    assert!(run(&tree, &tree.join("videos")).status.success());

    tree.file("videos/good.mp4");
    tree.file("videos/bad.mp4");
    let output = run(&tree, &tree.join("videos"));
    assert!(output.status.success(), "{output:?}");
    assert!(tree.exists("videos/good.1080p.mp4"));
}

#[test]
fn renames_move_the_entries_of_an_existing_filefind_index() {
    let tree = TempTree::with_entries(&["videos/movie.mp4", "videos/other.mp4", "home/"]);
    let index = IndexFixture::create(
        &tree.join("home/filefind.db"),
        &tree.join("videos"),
        &[tree.join("videos/movie.mp4")],
    );

    let output = run(&tree, &tree.join("videos"));

    assert!(output.status.success(), "{output:?}");
    assert!(tree.exists("videos/other.1080p.mp4"));
    assert_eq!(index.indexed_paths(), vec!["movie.1080p.mp4"]);
}

#[test]
fn version_flag_prints_the_build_metadata() {
    let output = Command::new(env!("CARGO_BIN_EXE_vres"))
        .arg("-V")
        .output()
        .expect("vres should start and exit");

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("vres {}\n", cli_tools_version::VERSION_INFO)
    );
}

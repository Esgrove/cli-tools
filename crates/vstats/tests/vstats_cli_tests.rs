//! Exit status of video statistics runs with an isolated `ffprobe`.

use std::process::{Command, Output};

use cli_tools_common::test_support::{TempTree, fake_tool};

/// Run the CLI with fake tools and no user configuration.
fn run(tree: &TempTree) -> Output {
    fake_tool(
        &tree.dir("bin"),
        "ffprobe",
        r"#!/bin/sh
for argument; do input=$argument; done
case $input in
    *[/\\]good.mp4) printf 'codec_name=h264\nwidth=1920\nheight=1080\nduration=10\n';;
    *) echo 'test probe failure' >&2; exit 1;;
esac
",
    );
    isolated_vstats(tree).output().expect("vstats should start and exit")
}

/// A vstats command for the "videos" directory with only the tree's "bin" directory on `PATH`.
fn isolated_vstats(tree: &TempTree) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vstats"));
    command
        .arg(tree.dir("videos"))
        .env("PATH", tree.dir("bin"))
        .env("HOME", tree.dir("home"))
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        // Windows resolves the data directory from the known folder API and ignores HOME.
        .env("CLI_TOOLS_DB", tree.join("home/cli-tools.db"))
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME");
    command
}

#[test]
fn a_missing_ffprobe_stops_the_run_with_one_error() {
    let tree = TempTree::with_entries(&["videos/movie.mp4"]);

    let output = isolated_vstats(&tree).output().expect("vstats should start and exit");

    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ffprobe not found"),
        "{output:?}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("could not be probed"));
}

#[test]
fn all_probes_fail() {
    let tree = TempTree::with_entries(&["videos/bad.mp4"]);
    let output = run(&tree);

    assert!(String::from_utf8_lossy(&output.stdout).contains("could not be probed"));
    assert!(!output.status.success(), "{output:?}");
}

#[test]
fn empty_and_partially_successful_scans_succeed() {
    let tree = TempTree::new();
    assert!(run(&tree).status.success());

    tree.file("videos/good.mp4");
    tree.file("videos/bad.mp4");
    let output = run(&tree);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("good.mp4"));
}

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

/// Write a fake probe that reports the given size, the duration stored in the file, and fails for "bad.mp4".
fn fake_sized_probe(tree: &TempTree, width: u32, height: u32) {
    fake_tool(
        &tree.dir("bin"),
        "ffprobe",
        &format!(
            r#"#!/bin/sh
for argument; do input=$argument; done
case $input in
    *[/\\]bad.mp4) echo 'test probe failure' >&2; exit 1;;
esac
read -r duration < "$input"
printf 'codec_name=h264\nwidth={width}\nheight={height}\nduration=%s\n' "$duration"
"#
        ),
    );
}

#[test]
fn cached_stale_uncached_and_unreadable_files_keep_their_order_and_cache_use() {
    let tree = TempTree::new();
    tree.file_with("videos/current.mp4", "30");
    tree.file_with("videos/nested/stale.mp4", "20");
    tree.file_with("videos/nested/deep/tied.mp4", "30");
    fake_sized_probe(&tree, 1280, 720);
    let first = isolated_vstats(&tree)
        .args(["--recurse", "--verbose"])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");

    tree.file_with("videos/nested/stale.mp4", "40");
    tree.file_with("videos/nested/uncached.mp4", "30");
    tree.file_with("videos/nested/bad.mp4", "10");
    fake_sized_probe(&tree, 1920, 1080);
    let second = isolated_vstats(&tree)
        .args(["--recurse", "--verbose"])
        .output()
        .unwrap();

    assert!(second.status.success(), "{second:?}");
    let stdout = String::from_utf8_lossy(&second.stdout).replace('\\', "/");
    let rows: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains(".mp4 |"))
        .map(str::trim)
        .collect();
    assert_eq!(
        rows,
        [
            "nested/stale.mp4 | 40.0s | 1920x1080 | h264 | 2 B",
            "nested/uncached.mp4 | 30.0s | 1920x1080 | h264 | 2 B",
            "current.mp4 | 30.0s | 1280x720 | h264 | 2 B",
            "nested/deep/tied.mp4 | 30.0s | 1280x720 | h264 | 2 B",
        ]
    );
    assert!(stdout.contains("1 file could not be probed"), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("test probe failure"),
        "{second:?}"
    );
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

//! Integration tests that run vres against the real `ffmpeg` and `ffprobe`.
//!
//! The videos are generated with `ffmpeg`,
//! so a change in how a new version writes videos or how `ffprobe` reports their size and rotation shows up here.
//! The tests are skipped with a note when `ffmpeg` or `ffprobe` is not installed.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;

/// Whether `ffmpeg` and `ffprobe` are installed, printing a note when they are not.
fn media_tools_available() -> bool {
    let available = cli_tools_common::command_exists("ffmpeg") && cli_tools_common::command_exists("ffprobe");
    if !available {
        eprintln!("Skipping a real media test, since ffmpeg and ffprobe are not both on PATH");
    }
    available
}

/// Run `ffmpeg` quietly with the given arguments and require success.
fn ffmpeg(arguments: &[&str], output: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(arguments)
        .arg(output)
        .status()
        .expect("ffmpeg should start");
    assert!(status.success(), "ffmpeg should write {}", output.display());
}

/// Write a one second test video with the given stored size.
fn generate_video(path: &Path, width: u32, height: u32) {
    let source = format!("color=c=black:s={width}x{height}:r=5:d=1");
    ffmpeg(&["-f", "lavfi", "-i", &source, "-c:v", "mpeg4"], path);
}

/// Write a test video stored at the given size with display rotation metadata.
fn generate_rotated_video(directory: &Path, path: &Path, width: u32, height: u32, degrees: i32) {
    let unrotated = directory.join("unrotated.source.mkv");
    generate_video(&unrotated, width, height);
    let unrotated_text = unrotated.to_string_lossy().into_owned();
    let degrees_text = degrees.to_string();
    ffmpeg(
        &["-display_rotation", &degrees_text, "-i", &unrotated_text, "-c", "copy"],
        path,
    );
    std::fs::remove_file(unrotated).expect("the source video should be removed");
}

/// Run vres on the tree's "videos" directory with the real tools and an isolated config and database.
fn run_vres(tree: &TempTree, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vres"))
        .args(arguments)
        .arg(tree.join("videos"))
        .env("HOME", tree.dir("home"))
        .env("CLI_TOOLS_CONFIG", "")
        .env("CLI_TOOLS_DB", tree.join("home/cli-tools.db"))
        .env("FILEFIND_DB", tree.join("home/filefind.db"))
        .env("FILEFIND_CONFIG", tree.join("home/filefind.toml"))
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("vres should start and exit")
}

/// Relative paths of the files in the tree's "videos" directory, leaving out the isolated database.
fn video_files(tree: &TempTree) -> Vec<String> {
    tree.files()
        .into_iter()
        .filter(|path| path.starts_with("videos/"))
        .collect()
}

#[test]
fn labels_follow_the_real_video_dimensions() {
    if !media_tools_available() {
        return;
    }
    let tree = TempTree::new();
    let videos = tree.dir("videos");
    generate_video(&videos.join("Plain.mp4"), 1280, 720);
    generate_video(&videos.join("Right.720p.mp4"), 1280, 720);
    generate_video(&videos.join("Wrong.1080p.x265.mp4"), 1280, 720);
    generate_video(&videos.join("Sized.2560x1440.mp4"), 1920, 1080);
    generate_video(&videos.join("Portrait.Vertical.mp4"), 720, 1280);
    generate_video(&videos.join("Double.Vertical.Vertical.720p.mp4"), 720, 1280);

    let output = run_vres(&tree, &["--recurse"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        video_files(&tree),
        [
            "videos/Double.Vertical.720p.mp4",
            "videos/Plain.720p.mp4",
            "videos/Portrait.Vertical.720p.mp4",
            "videos/Right.720p.mp4",
            "videos/Sized.1080p.mp4",
            "videos/Wrong.720p.x265.mp4",
        ]
    );
}

#[test]
fn a_rotated_video_is_labelled_by_its_displayed_size() {
    if !media_tools_available() {
        return;
    }
    let tree = TempTree::new();
    let videos = tree.dir("videos");
    generate_rotated_video(&videos, &videos.join("Rotated.mp4"), 1280, 720, 90);
    generate_rotated_video(&videos, &videos.join("Upside.Down.mp4"), 1280, 720, 180);

    let output = run_vres(&tree, &[]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        video_files(&tree),
        ["videos/Rotated.Vertical.720p.mp4", "videos/Upside.Down.720p.mp4"]
    );
}

#[test]
fn delete_mode_dry_run_lists_only_small_videos() {
    if !media_tools_available() {
        return;
    }
    let tree = TempTree::new();
    let videos = tree.dir("videos");
    generate_video(&videos.join("Small.mp4"), 320, 240);
    generate_video(&videos.join("Large.720p.mp4"), 1280, 720);

    let output = run_vres(&tree, &["--delete", "--print"]);

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Small.mp4"), "{stdout}");
    assert!(!stdout.contains("Large.720p.mp4"), "{stdout}");
    assert_eq!(video_files(&tree), ["videos/Large.720p.mp4", "videos/Small.mp4"]);
}

#[test]
fn an_unfinished_download_is_reported_without_failing_the_run() {
    if !media_tools_available() {
        return;
    }
    let tree = TempTree::new();
    let videos = tree.dir("videos");
    generate_video(&videos.join("Done.mp4"), 1280, 720);
    tree.file_with("videos/Downloading.mp4", "only the first bytes of a video");

    let output = run_vres(&tree, &[]);

    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Downloading.mp4"),
        "{output:?}"
    );
    assert_eq!(video_files(&tree), ["videos/Done.720p.mp4", "videos/Downloading.mp4"]);
}

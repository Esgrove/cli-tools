//! Exit status of thumbnail runs with isolated media tools.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use cli_tools_common::test_support::{TempTree, fake_tool};

/// Run the CLI with fake tools and no user configuration.
fn run(tree: &TempTree, arguments: &[&str]) -> Output {
    let bin = tree.dir("bin");
    fake_tool(
        &bin,
        "ffprobe",
        "#!/bin/sh\nprintf 'codec_name=h264\nwidth=1920\nheight=1080\nduration=100\n'\n",
    );
    fake_tool(
        &bin,
        "ffmpeg",
        r#"#!/bin/sh
input=""
prev=""
for argument; do
    if [ "$prev" = "-i" ]; then input=$argument; fi
    prev=$argument
    output=$argument
done
case $output in
    -version) exit 0;;
esac
case $input in
    *good.mp4) echo 'test thumbnail' > "$output";;
    *empty.mp4) exit 0;;
    *) echo 'test thumbnail failure' >&2; exit 1;;
esac
"#,
    );
    Command::new(env!("CARGO_BIN_EXE_thumbs"))
        .arg(tree.dir("videos"))
        .args(arguments)
        .env("PATH", bin)
        .env("HOME", tree.dir("home"))
        .env("CLI_TOOLS_DB", tree.join("cli-tools.db"))
        .env("CLI_TOOLS_CONFIG", "")
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("thumbs should start and exit")
}

#[test]
fn all_thumbnail_generations_fail() {
    let tree = TempTree::with_entries(&["videos/bad.mp4", "videos/skipped.mp4", "videos/Screens/skipped.jpg"]);
    let output = run(&tree, &[]);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("0 successful, 1 failed, 1 skipped"));
}

#[test]
fn skips_dry_runs_and_partial_success_are_successful() {
    let tree = TempTree::with_entries(&["videos/skipped.mp4", "videos/Screens/skipped.jpg"]);
    assert!(run(&tree, &[]).status.success());

    tree.file("videos/bad.mp4");
    assert!(run(&tree, &["--print"]).status.success());
    assert!(!tree.exists("videos/Screens/bad.jpg"));

    tree.file("videos/good.mp4");
    let output = run(&tree, &[]);
    assert!(output.status.success(), "{output:?}");
    assert!(tree.exists("videos/Screens/good.jpg"));
}

#[cfg(unix)]
#[test]
fn a_sheet_has_the_mode_of_a_new_file_and_keeps_the_mode_of_the_sheet_it_replaces() {
    let tree = TempTree::with_entries(&["videos/good.mp4"]);
    let mode = |path: &str| fs::metadata(tree.join(path)).unwrap().permissions().mode() & 0o777;

    assert!(run(&tree, &[]).status.success());
    assert_eq!(mode("videos/Screens/good.jpg"), mode("videos/good.mp4"));

    fs::set_permissions(tree.join("videos/Screens/good.jpg"), fs::Permissions::from_mode(0o640)).unwrap();
    assert!(run(&tree, &["--force"]).status.success());
    assert_eq!(mode("videos/Screens/good.jpg"), 0o640);
}

#[test]
fn a_missing_ffmpeg_stops_the_run_with_one_error() {
    let tree = TempTree::with_entries(&["videos/good.mp4"]);
    fake_tool(&tree.dir("bin"), "ffprobe", "#!/bin/sh\nexit 0\n");

    let output = Command::new(env!("CARGO_BIN_EXE_thumbs"))
        .arg(tree.dir("videos"))
        .env("PATH", tree.dir("bin"))
        .env("HOME", tree.dir("home"))
        .env("CLI_TOOLS_DB", tree.join("cli-tools.db"))
        .env("CLI_TOOLS_CONFIG", "")
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .expect("thumbs should start and exit");

    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("ffmpeg not found"),
        "{output:?}"
    );
    assert!(!tree.exists("videos/Screens"));
}

#[test]
fn empty_ffmpeg_output_fails_and_preserves_existing_thumbnail_under_force() {
    let tree = TempTree::with_entries(&["videos/empty.mp4"]);

    let first = run(&tree, &[]);
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    assert!(
        String::from_utf8_lossy(&first.stdout).contains("0 successful, 1 failed"),
        "{first:?}"
    );
    assert!(!tree.exists("videos/Screens/empty.jpg"));
    let leftover: Vec<_> = std::fs::read_dir(tree.join("videos/Screens"))
        .expect("screens dir should exist")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftover.is_empty(),
        "staged temp file should be cleaned up: {leftover:?}"
    );

    tree.file_with("videos/Screens/empty.jpg", "valid thumbnail");
    let forced = run(&tree, &["--force"]);
    assert_eq!(forced.status.code(), Some(1), "{forced:?}");
    assert_eq!(
        tree.read("videos/Screens/empty.jpg"),
        "valid thumbnail",
        "--force must not overwrite an existing thumbnail with an empty ffmpeg output"
    );
}

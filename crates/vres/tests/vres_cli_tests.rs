//! Exit status of resolution labeling runs with an isolated `ffprobe`.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::{TempTree, fake_tool};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};
use filefind_common::test_support::IndexFixture;

/// Run the CLI with a fake probe and no user configuration.
fn run(tree: &TempTree, input: &Path) -> Output {
    fake_probe(tree, 1920, 1080);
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
fn a_file_skipped_for_a_taken_target_name_counts_as_a_failure() {
    let tree = TempTree::with_entries(&["videos/clip.1920x1080.mp4", "videos/clip.mp4"]);
    tree.dir("home");
    // Another tool holds the first file, so the second one is all the work the run could do.
    let store = ActiveLockStore::open_at(tree.join("home/cli-tools.db"), "other").unwrap();
    let AcquireOutcome::Acquired(_guard) = store
        .try_acquire(&[tree.join("videos/clip.1920x1080.mp4")], "test")
        .unwrap()
    else {
        panic!("the lock should be free");
    };

    let output = run(&tree, &tree.join("videos"));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("another file is already renamed"), "{output:?}");
    assert!(!output.status.success(), "{output:?}");
    assert!(tree.exists("videos/clip.1920x1080.mp4") && tree.exists("videos/clip.mp4"));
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

/// Write a fake probe that reports the given dimensions and fails for files named "bad.mp4".
fn fake_probe(tree: &TempTree, width: u32, height: u32) {
    fake_tool(
        &tree.dir("bin"),
        "ffprobe",
        &format!(
            r"#!/bin/sh
for argument; do input=$argument; done
case $input in
    *[/\\]bad.mp4) echo 'test probe failure' >&2; exit 1;;
    *) printf 'width={width}\nheight={height}\n';;
esac
"
        ),
    );
}

#[test]
fn cached_stale_uncached_and_unreadable_files_keep_their_order_and_cache_use() {
    let tree = TempTree::new();
    tree.file_with("videos/a_current.mp4", "current");
    tree.file_with("videos/nested/b_stale.mp4", "stale");
    tree.file_with("videos/nested/deep/c_current.mp4", "current");
    fake_probe(&tree, 1280, 720);
    let first = isolated_vres(&tree, &tree.join("videos"))
        .args(["--print", "--recurse"])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");

    tree.file_with("videos/nested/b_stale.mp4", "stale and longer");
    tree.file_with("videos/nested/d_uncached.mp4", "uncached");
    tree.file_with("videos/nested/bad.mp4", "unreadable");
    fake_probe(&tree, 1920, 1080);
    let second = isolated_vres(&tree, &tree.join("videos"))
        .args(["--print", "--recurse"])
        .output()
        .unwrap();

    assert!(second.status.success(), "{second:?}");
    let stdout = String::from_utf8_lossy(&second.stdout);
    let renames: Vec<String> = stdout
        .lines()
        .filter_map(|line| {
            let path = line.split_whitespace().last()?;
            let name = Path::new(path).file_name()?.to_string_lossy();
            name.ends_with(".mp4")
                .then(|| format!("{} {}", line.split_whitespace().next().unwrap_or_default(), name))
        })
        .collect();
    assert_eq!(
        renames,
        [
            "1280x720 a_current.720p.mp4",
            "1280x720 c_current.720p.mp4",
            "1920x1080 b_stale.1080p.mp4",
            "1920x1080 d_uncached.1080p.mp4",
        ]
    );
    assert!(stdout.contains("Would rename 4 files"), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("test probe failure"),
        "{second:?}"
    );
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
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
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

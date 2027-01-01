//! End to end tests for the `trackrename` binary on temporary music directories.
//!
//! Each test copies tagged fixtures, or writes unreadable MP3 files, into a temporary tree,
//! runs the compiled binary on it, and asserts the files, the tags, the logs, and the filefind index afterwards.
//! Conversions run a fake `ffmpeg` from a temporary `PATH`.
//! The binary runs with an empty `CLI_TOOLS_CONFIG`, so it reads no user config,
//! and keeps its state database inside an empty home directory.
//! The filefind index variables and the Serato Subcrates directory point into the home directory,
//! so no run touches the user's index or crates.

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

/// Fixture with extended tags, including a genre, relative to the crate directory.
const EXTENDED_FIXTURE: &str = "tests/files/extended_tags/Extended Tags - Song - 16-44.mp3";

/// AIF fixture that the fake `ffmpeg` writes as its conversion output.
#[cfg(target_os = "linux")]
const AIF_FIXTURE: &str = "tests/files/basic_tags/Basic Tags - Song - 16-44.aif";

/// Start of an MP3 file whose `ID3v2` header names an unsupported version, so reading its tags fails.
const UNREADABLE_MP3_HEADER: &[u8] = b"ID3\x09\x00\x00\x00\x00\x01\x00";

/// Untagged MP3 fixture whose audio follows the written tags.
const UNTAGGED_FIXTURE: &str = "tests/files/no_tags/No Tags - Song - 16-44.mp3";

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
        // Windows resolves the Serato directory without HOME, so tests would write the user's Duplicates crate.
        .env("CLI_TOOLS_SERATO_SUBCRATES", subcrates_directory(home))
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

/// Serato Subcrates directory the binary uses under `home`, which only tests that create it have.
fn subcrates_directory(home: &Path) -> PathBuf {
    home.join("Music/_Serato_/Subcrates")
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

/// Copy the fixture at `fixture`, relative to the crate directory, to `relative` inside `tree`.
fn copy_named_fixture(tree: &TempTree, fixture: &str, relative: &str) -> PathBuf {
    let destination = tree.file(relative);
    fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture), &destination).expect("the fixture should be copied");
    destination
}

/// Write an MP3 file whose tags cannot be read to `relative` inside `tree`.
fn write_unreadable_mp3(tree: &TempTree, relative: &str) -> PathBuf {
    let mut contents = UNREADABLE_MP3_HEADER.to_vec();
    contents.extend(std::iter::repeat_n(0xAB_u8, 2048));
    tree.file_with(relative, contents)
}

/// Run the binary in `working_directory` with extra environment variables.
fn run_trackrename_with(
    home: &Path,
    arguments: &[&str],
    root: &Path,
    working_directory: &Path,
    environment: &[(&str, &std::ffi::OsStr)],
) -> Output {
    let mut command = trackrename_command(home);
    command.current_dir(working_directory).args(arguments).arg(root);
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().expect("the trackrename binary should run")
}

/// Standard error as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Artist and title tags read back from the file.
fn read_artist_and_title(path: &Path) -> (Option<String>, Option<String>) {
    let track = track_rename::track::Track::try_from_path(path).expect("the track should be created");
    let tags = track.read_tags(false).expect("the tags should be read");
    (tags.artist().map(String::from), tags.title().map(String::from))
}

#[test]
fn tags_only_fixes_the_tags_and_keeps_the_file_name() {
    let tree = music_tree();
    let home = TempTree::new();

    let output = run_trackrename(home.path(), &["--force", "--tags-only"], &tree.join("Music"));

    assert_success(&output);
    assert!(tree.exists(UNFORMATTED_NAME));
    assert!(!tree.exists(FORMATTED_NAME));
    assert_eq!(
        read_artist_and_title(&tree.join(UNFORMATTED_NAME)),
        (Some("Basic Tags".to_string()), Some("Song (16-44)".to_string()))
    );
}

#[test]
fn fixed_tags_wait_for_the_next_run_to_rename_without_the_rename_flag() {
    let tree = music_tree();
    let home = TempTree::new();

    let first = run_trackrename(home.path(), &["--force"], &tree.join("Music"));
    assert_success(&first);
    assert!(stdout(&first).contains("Fix tags:"), "{}", stdout(&first));
    assert!(tree.exists(UNFORMATTED_NAME), "the first run should only fix the tags");

    let second = run_trackrename(home.path(), &["--force"], &tree.join("Music"));
    assert_success(&second);
    assert!(stdout(&second).contains("Rename file:"), "{}", stdout(&second));
    assert!(tree.exists(FORMATTED_NAME));
    assert!(!tree.exists(UNFORMATTED_NAME));
}

#[test]
fn renames_nested_tracks_of_every_format() {
    let tree = TempTree::new();
    let home = TempTree::new();
    for extension in ["aif", "flac", "m4a", "mp3"] {
        copy_named_fixture(
            &tree,
            &format!("tests/files/basic_tags/Basic Tags - Song - 16-44.{extension}"),
            &format!("Music/{extension}/Deeper/unformatted.{extension}"),
        );
    }

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    for extension in ["aif", "flac", "m4a", "mp3"] {
        let renamed = format!("Music/{extension}/Deeper/Basic Tags - Song (16-44).{extension}");
        assert!(tree.exists(&renamed), "missing {renamed} in {:?}", tree.files());
        assert_eq!(
            read_artist_and_title(&tree.join(&renamed)),
            (Some("Basic Tags".to_string()), Some("Song (16-44)".to_string()))
        );
    }
}

#[test]
fn case_only_change_renames_the_file() {
    let tree = TempTree::new();
    let home = TempTree::new();
    copy_fixture(&tree, "Music/basic tags - song (16-44).mp3");

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert_eq!(tree.files(), vec![FORMATTED_NAME.to_string()]);
}

#[test]
fn duplicates_in_different_directories_are_listed_and_written_to_a_serato_crate() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let subcrates = home.dir("Music/_Serato_/Subcrates");
    copy_fixture(&tree, "Music/First/Basic Tags - Song (16-44).mp3");
    copy_fixture(&tree, "Music/Second/basic_tags_song.mp3");

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Duplicates (1):"), "{text}");
    assert!(tree.exists("Music/Second/Basic Tags - Song (16-44).mp3"));
    let duplicates = track_rename::serato::serato_crate::SeratoCrate::from_file(&subcrates.join("Duplicates.crate"))
        .expect("the duplicates crate should be written");
    assert_eq!(duplicates.track_count(), 2);
}

#[test]
fn duplicate_in_the_same_directory_is_kept_under_its_own_name() {
    let tree = TempTree::new();
    let home = TempTree::new();
    copy_fixture(&tree, "Music/first copy.mp3");
    copy_fixture(&tree, "Music/second copy.mp3");

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert!(stdout(&output).contains("Duplicate:"), "{}", stdout(&output));
    assert!(tree.exists(FORMATTED_NAME));
    assert_eq!(tree.files().len(), 2, "no file should be lost: {:?}", tree.files());
}

#[test]
fn excluded_tracks_from_the_user_config_are_left_untouched() {
    let tree = music_tree();
    let home = TempTree::new();
    let config = home.file_with("cli-tools.toml", "[track_rename]\nexclude = [\"basic_tags_song\"]\n");

    let output = run_trackrename_with(
        home.path(),
        &ARGUMENTS,
        &tree.join("Music"),
        tree.path(),
        &[("CLI_TOOLS_CONFIG", config.as_os_str())],
    );

    assert_success(&output);
    assert!(tree.exists(UNFORMATTED_NAME));
    assert!(!tree.exists(FORMATTED_NAME));
}

#[test]
fn hidden_unsupported_and_other_files_are_left_untouched() {
    let tree = music_tree();
    let home = TempTree::new();
    copy_fixture(&tree, "Music/.hidden_song.mp3");
    tree.file_with("Music/Recording.wav", "not audio");
    tree.file_with("Music/notes.txt", "unrelated");

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert_eq!(
        tree.files(),
        vec![
            "Music/.hidden_song.mp3".to_string(),
            FORMATTED_NAME.to_string(),
            "Music/Recording.wav".to_string(),
            "Music/notes.txt".to_string(),
        ]
    );
}

#[test]
fn unreadable_files_are_logged_to_the_working_directory() {
    let tree = TempTree::new();
    let home = TempTree::new();
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--log"],
        &tree.join("Music"),
        tree.path(),
        &[],
    );

    assert_success(&output);
    assert!(stdout(&output).contains("Failed:      1"), "{}", stdout(&output));
    let log = tree.read("track-rename-failed.txt");
    assert!(log.contains("broken.mp3"), "{log}");
    assert!(tree.exists("Music/broken.mp3"));
}

#[test]
fn an_unreadable_file_is_reported_again_on_the_next_run() {
    let tree = TempTree::new();
    let home = TempTree::new();
    write_unreadable_mp3(&tree, "Music/broken.mp3");
    for arguments in [&["--print"][..], &["--force"], &["--rename"]] {
        let output = run_trackrename_with(home.path(), arguments, &tree.join("Music"), tree.path(), &[]);
        assert_success(&output);
        assert!(
            stdout(&output).contains("Failed:      1"),
            "{arguments:?}: {}",
            stdout(&output)
        );
    }
}

#[test]
fn genre_statistics_are_printed_and_logged_to_the_working_directory() {
    let tree = TempTree::new();
    let home = TempTree::new();
    copy_named_fixture(&tree, EXTENDED_FIXTURE, "Music/extended.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--print", "--genre"],
        &tree.join("Music"),
        tree.path(),
        &[],
    );

    assert_success(&output);
    assert!(stdout(&output).contains("Genres (1):"), "{}", stdout(&output));
    assert_eq!(tree.read("genres.txt"), "Electronic\n");
}

#[test]
fn convert_without_ffmpeg_fails_before_touching_files() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("empty-path");
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--convert"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", tools.as_os_str())],
    );

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("ffmpeg command was not found"),
        "{}",
        stderr(&output)
    );
    assert!(tree.exists("Music/broken.mp3"));
}

#[test]
fn failed_conversion_keeps_the_original_mp3() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    cli_tools_common::test_support::fake_tool(&tools, "ffmpeg", "#!/bin/sh\necho 'conversion failed' >&2\nexit 1\n");
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--convert"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", tools.as_os_str())],
    );

    assert_success(&output);
    assert!(
        stderr(&output).contains("FFmpeg error: conversion failed"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("Failed:      1"), "{}", stdout(&output));
    assert_eq!(tree.files(), vec!["Music/broken.mp3".to_string()]);
}

/// A conversion that stops partway leaves nothing behind that a retry or the next scan would trip over.
#[test]
fn conversion_that_fails_partway_removes_its_output_and_can_be_retried() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    cli_tools_common::test_support::fake_tool(
        &tools,
        "ffmpeg",
        "#!/bin/sh\nfor last; do :; done\nprintf 'partial' > \"$last\"\necho 'conversion failed' >&2\nexit 1\n",
    );
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    for attempt in 1..=2 {
        let output = run_trackrename_with(
            home.path(),
            &["--force", "--convert"],
            &tree.join("Music"),
            tree.path(),
            &[("PATH", tools.as_os_str())],
        );

        assert_success(&output);
        assert!(
            stderr(&output).contains("FFmpeg error: conversion failed"),
            "attempt {attempt}: {}",
            stderr(&output)
        );
        assert_eq!(tree.files(), vec!["Music/broken.mp3".to_string()], "attempt {attempt}");
    }
}

#[test]
fn conversion_without_an_output_file_keeps_the_original_mp3() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    cli_tools_common::test_support::fake_tool(&tools, "ffmpeg", "#!/bin/sh\nexit 0\n");
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--convert"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", tools.as_os_str())],
    );

    assert_success(&output);
    assert!(
        stderr(&output).contains("Converted file does not exist"),
        "{}",
        stderr(&output)
    );
    assert_eq!(tree.files(), vec!["Music/broken.mp3".to_string()]);
}

/// The successful conversion moves the MP3 to the trash,
/// which only stays inside the temporary home directory on Linux.
#[cfg(target_os = "linux")]
#[test]
fn successful_conversion_replaces_the_mp3_with_the_aif_file() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    let aif = Path::new(env!("CARGO_MANIFEST_DIR")).join(AIF_FIXTURE);
    let script = format!("#!/bin/sh\nfor last; do :; done\ncp '{}' \"$last\"\n", aif.display());
    cli_tools_common::test_support::fake_tool(&tools, "ffmpeg", &script);
    write_unreadable_mp3(&tree, "Music/broken.mp3");
    let indexed = ["Music", "Music/broken.mp3"].map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);
    // The script runs `cp`, so the inherited path follows the tool directory that holds the fake ffmpeg.
    let path = std::env::join_paths(
        std::iter::once(tools.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
    )
    .expect("the search path should join");

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--convert", "--rename"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", path.as_os_str())],
    );

    assert_success(&output);
    assert!(
        stdout(&output).contains("Conversion successful"),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(tree.files(), vec!["Music/Basic Tags - Song (16-44).aif".to_string()]);
    assert_eq!(
        index.indexed_paths(),
        vec!["Music", "Music/Basic Tags - Song (16-44).aif"]
    );
}

#[test]
fn modified_tracks_are_processed_again_after_a_stored_run() {
    let tree = music_tree();
    let home = TempTree::new();
    let first = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));
    assert_success(&first);

    let renamed = tree.join(FORMATTED_NAME);
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&renamed)
        .expect("the renamed file should open")
        .set_modified(future)
        .expect("the modified time should be set");

    let second = run_trackrename(home.path(), &["--force", "--verbose"], &tree.join("Music"));

    assert_success(&second);
    assert!(
        stdout(&second).contains("0 new tracks added, 1 existing tracks updated"),
        "{}",
        stdout(&second)
    );
}

/// File names with bytes that are not valid UTF-8 get a formatted name without them.
///
/// The test does nothing on file systems that reject such names, like APFS.
#[cfg(unix)]
#[test]
fn non_utf8_file_name_is_renamed_without_losing_the_file() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let Some(path) = tree.non_utf8_file("Music", "invalid", "mp3") else {
        return;
    };
    fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE), &path).expect("the fixture should be copied");

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert_eq!(tree.files(), vec![FORMATTED_NAME.to_string()]);
}

#[test]
fn closed_input_declines_the_confirmation_prompt() {
    let tree = music_tree();
    let home = TempTree::new();

    let output = run_trackrename(home.path(), &["--rename"], &tree.join("Music"));

    assert_success(&output);
    assert!(tree.exists(UNFORMATTED_NAME), "{}", stdout(&output));
    assert!(!tree.exists(FORMATTED_NAME));
}

#[test]
fn only_a_yes_or_an_empty_answer_confirms_a_change() {
    for (answer, renamed) in [
        ("y\ny\n", true),
        ("\n\n", true),
        ("yes\nyes\n", true),
        ("maybe\nmaybe\n", false),
    ] {
        let tree = music_tree();
        let home = TempTree::new();
        let mut child = trackrename_command(home.path())
            .arg("--rename")
            .arg(tree.join("Music"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the trackrename binary should start");
        std::io::Write::write_all(
            &mut child.stdin.take().expect("stdin should be piped"),
            answer.as_bytes(),
        )
        .expect("the answer should be written");
        let output = child.wait_with_output().expect("the trackrename binary should finish");

        assert_success(&output);
        assert_eq!(
            tree.exists(FORMATTED_NAME),
            renamed,
            "answer {answer:?}\n{}",
            stdout(&output)
        );
    }
}

/// Build an `ID3v2.4` frame whose size is written as a plain big-endian integer, as some taggers do.
fn plain_size_frame(id: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut frame = id.to_vec();
    frame.extend(u32::try_from(body.len()).expect("the frame should fit").to_be_bytes());
    frame.extend([0, 0]);
    frame.extend_from_slice(body);
    frame
}

/// Write an MP3 file with an `ID3v2.4` tag of the given frames before the untagged fixture audio.
fn write_id3v2_4_mp3(tree: &TempTree, relative: &str, frames: &[u8]) -> PathBuf {
    let mut body = frames.to_vec();
    body.extend([0; 64]);
    let size = u32::try_from(body.len()).expect("the tag should fit");
    let mut contents = b"ID3\x04\x00\x00".to_vec();
    contents.extend([3, 2, 1, 0].map(|group| ((size >> (group * 7)) & 0x7f) as u8));
    contents.extend(body);
    contents.extend(
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(UNTAGGED_FIXTURE)).expect("the fixture should be read"),
    );
    tree.file_with(relative, contents)
}

/// Latin-1 text frame body.
fn text_body(value: &str) -> Vec<u8> {
    [&[0][..], value.as_bytes()].concat()
}

/// Text frame value read back from the file.
fn read_text_frame(path: &Path, id: &str) -> Option<String> {
    let track = track_rename::track::Track::try_from_path(path).expect("the track should be created");
    let tags = track.read_tags(false).expect("the tags should be read");
    let tag = tags.get_id3().expect("the file should have an ID3 tag");
    tag.get_text(&lofty::id3::v2::FrameId::Valid(std::borrow::Cow::Owned(id.to_string())))
        .map(String::from)
}

#[test]
fn all_tags_keeps_the_frames_of_a_version_4_tag_with_plain_frame_sizes() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let mut frames = plain_size_frame(*b"COMM", &[&[0][..], b"eng\0", &[b'c'; 195]].concat());
    for (id, value) in [
        (b"TALB", "Album"),
        (b"TCON", "House"),
        (b"TKEY", "8A"),
        (b"TBPM", "124"),
    ] {
        frames.extend(plain_size_frame(*id, &text_body(value)));
    }
    let path = write_id3v2_4_mp3(&tree, "Music/Artist - Song.mp3", &frames);

    let output = run_trackrename(home.path(), &["--force", "--all-tags"], &tree.join("Music"));

    assert_success(&output);
    for (id, value) in [("TALB", "Album"), ("TCON", "House"), ("TKEY", "8A"), ("TBPM", "124")] {
        assert_eq!(
            read_text_frame(&path, id).as_deref(),
            Some(value),
            "{id}\n{}",
            stdout(&output)
        );
    }
}

#[test]
fn file_whose_id3_tag_cannot_be_walked_is_left_unchanged() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let mut body = Vec::new();
    for (id, value) in [(b"TPE1", "Artist"), (b"TIT2", "Song")] {
        body.extend(id);
        body.extend(
            u32::try_from(value.len() + 1)
                .expect("the frame should fit")
                .to_be_bytes(),
        );
        body.extend([0, 0]);
        body.extend(text_body(value));
    }
    // The album frame claims more bytes than the tag holds.
    body.extend(b"TALB\x00\x00\x10\x00\x00\x00\x00Album");
    let size = u32::try_from(body.len()).expect("the tag should fit");
    let mut contents = b"ID3\x03\x00\x00".to_vec();
    contents.extend([3, 2, 1, 0].map(|group| ((size >> (group * 7)) & 0x7f) as u8));
    contents.extend(body);
    contents.extend(
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(UNTAGGED_FIXTURE)).expect("the fixture should be read"),
    );
    let path = tree.file_with("Music/unformatted name.mp3", &contents);

    let output = run_trackrename_with(
        home.path(),
        &["--force", "--all-tags", "--rename", "--log"],
        &tree.join("Music"),
        tree.path(),
        &[],
    );

    assert_success(&output);
    assert_eq!(fs::read(&path).expect("the file should keep its name"), contents);
    assert!(stderr(&output).contains("unformatted name.mp3"), "{}", stderr(&output));
    assert!(stdout(&output).contains("Unreadable:  1"), "{}", stdout(&output));
    assert!(tree.read("track-rename-failed.txt").contains("unformatted name.mp3"));
}

/// Install a fake `ffmpeg` in `tools` that creates `marker` when it runs and then fails.
fn marker_ffmpeg(tools: &Path, marker: &Path) {
    let script = format!("#!/bin/sh\n: > '{}'\nexit 1\n", marker.display());
    cli_tools_common::test_support::fake_tool(tools, "ffmpeg", &script);
}

#[test]
fn print_mode_does_not_convert_an_unreadable_mp3() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    let marker = home.join("ffmpeg-ran");
    marker_ffmpeg(&tools, &marker);
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--print", "--convert"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", tools.as_os_str())],
    );

    assert_success(&output);
    assert!(!marker.exists(), "ffmpeg should not run in print mode");
    assert!(
        stdout(&output).contains("Would convert MP3 to AIF"),
        "{}",
        stdout(&output)
    );
    assert_eq!(tree.files(), vec!["Music/broken.mp3".to_string()]);
}

#[test]
fn conversion_without_confirmation_does_not_run() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let tools = home.dir("tools");
    let marker = home.join("ffmpeg-ran");
    marker_ffmpeg(&tools, &marker);
    write_unreadable_mp3(&tree, "Music/broken.mp3");

    let output = run_trackrename_with(
        home.path(),
        &["--convert"],
        &tree.join("Music"),
        tree.path(),
        &[("PATH", tools.as_os_str())],
    );

    assert_success(&output);
    assert!(!marker.exists(), "ffmpeg should not run without a confirmation");
    assert_eq!(tree.files(), vec!["Music/broken.mp3".to_string()]);
}

#[test]
fn print_mode_does_not_write_the_duplicates_crate() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let subcrates = home.dir("Music/_Serato_/Subcrates");
    copy_fixture(&tree, "Music/First/Basic Tags - Song (16-44).mp3");
    copy_fixture(&tree, "Music/Second/Basic Tags - Song (16-44).mp3");

    let output = run_trackrename(home.path(), &["--print"], &tree.join("Music"));

    assert_success(&output);
    assert!(stdout(&output).contains("Duplicates (1):"), "{}", stdout(&output));
    assert!(!subcrates.join("Duplicates.crate").exists(), "{}", stdout(&output));
}

#[test]
fn a_name_too_long_to_rename_does_not_stop_the_following_tracks() {
    let tree = music_tree();
    let home = TempTree::new();
    let long_title = "Long".repeat(75);
    let mut frames = Vec::new();
    for (id, value) in [(b"TPE1", "Artist"), (b"TIT2", long_title.as_str())] {
        frames.extend(id);
        frames.extend(
            u32::try_from(value.len() + 1)
                .expect("the frame should fit")
                .to_be_bytes(),
        );
        frames.extend([0, 0]);
        frames.extend(text_body(value));
    }
    let size = u32::try_from(frames.len()).expect("the tag should fit");
    let mut contents = b"ID3\x03\x00\x00".to_vec();
    contents.extend([3, 2, 1, 0].map(|group| ((size >> (group * 7)) & 0x7f) as u8));
    contents.extend(frames);
    contents.extend(
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(UNTAGGED_FIXTURE)).expect("the fixture should be read"),
    );
    tree.file_with("Music/a long one.mp3", contents);

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert!(tree.exists("Music/a long one.mp3"));
    assert!(tree.exists(FORMATTED_NAME), "{}", stdout(&output));
}

#[test]
fn blank_artist_tag_keeps_the_file_name() {
    let tree = TempTree::new();
    let home = TempTree::new();
    let mut frames = Vec::new();
    for (id, value) in [(b"TPE1", " "), (b"TIT2", "Song Title")] {
        frames.extend(id);
        frames.extend(
            u32::try_from(value.len() + 1)
                .expect("the frame should fit")
                .to_be_bytes(),
        );
        frames.extend([0, 0]);
        frames.extend(text_body(value));
    }
    let size = u32::try_from(frames.len()).expect("the tag should fit");
    let mut contents = b"ID3\x03\x00\x00".to_vec();
    contents.extend([3, 2, 1, 0].map(|group| ((size >> (group * 7)) & 0x7f) as u8));
    contents.extend(frames);
    contents.extend(
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(UNTAGGED_FIXTURE)).expect("the fixture should be read"),
    );
    let path = tree.file_with("Music/Real Artist - Song Title.mp3", contents);

    let output = run_trackrename(home.path(), &ARGUMENTS, &tree.join("Music"));

    assert_success(&output);
    assert_eq!(
        tree.files(),
        vec!["Music/Real Artist - Song Title.mp3".to_string()],
        "{}",
        stdout(&output)
    );
    assert_eq!(
        read_artist_and_title(&path),
        (Some("Real Artist".to_string()), Some("Song Title".to_string()))
    );
}

#[test]
fn an_unresolved_duplicate_is_reported_on_every_run() {
    let tree = TempTree::new();
    let home = TempTree::new();
    copy_fixture(&tree, "Music/first copy.mp3");
    copy_fixture(&tree, "Music/second copy.mp3");

    let mut last = None;
    for _ in 0..3 {
        let output = run_trackrename(home.path(), &["--force"], &tree.join("Music"));
        assert_success(&output);
        last = Some(output);
    }

    let last = last.expect("the runs should produce output");
    assert!(stdout(&last).contains("Duplicate:"), "{}", stdout(&last));
    assert_eq!(tree.files().len(), 2, "no file should be lost: {:?}", tree.files());
}

#[test]
fn all_tags_names_the_file_before_asking_to_rewrite_unchanged_tags() {
    let tree = TempTree::new();
    let home = TempTree::new();
    copy_fixture(&tree, FORMATTED_NAME);
    let first = run_trackrename(home.path(), &["--force", "--tags-only"], &tree.join("Music"));
    assert_success(&first);

    let mut child = trackrename_command(home.path())
        .arg("--all-tags")
        .arg(tree.join("Music"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the trackrename binary should start");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin should be piped"), b"n\n")
        .expect("the answer should be written");
    let output = child.wait_with_output().expect("the trackrename binary should finish");

    assert_success(&output);
    let text = stdout(&output);
    let name = text
        .find("Basic Tags - Song (16-44).mp3")
        .expect("the file should be named");
    let prompt = text.find("Proceed?").expect("the run should ask");
    assert!(name < prompt, "{text}");
    assert!(text.contains("Write tags:"), "{text}");
}

//! End to end tests for the `dirmove` binary on nested directory trees.
//!
//! Each test runs the compiled binary against a temporary tree and asserts the whole tree afterwards.
//! The binary runs with an empty `CLI_TOOLS_CONFIG`, so it reads no user config,
//! and keeps its name database inside an empty home directory.
//! The auto flag answers every prompt, or the test writes the answers to standard input, so no test waits for input.
//! The filefind index variables point into the home directory, so no run touches the user's index.

use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use cli_tools_common::test_support::TempTree;
#[cfg(windows)]
use cli_tools_common::test_support::create_junction;
use cli_tools_db::legacy_sqlite::rusqlite::{Connection, params};
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};
use cli_tools_media::scan_cache::PENDING_FILES_TABLE;
use filefind_common::test_support::IndexFixture;
use redb::{ReadableDatabase, ReadableTable};

/// Arguments for an automatic recursive run that also unpacks "subs" directories.
const ARGUMENTS: [&str; 4] = ["--auto", "--recurse", "--unpack", "subs"];

/// Run the binary with the given arguments and an empty home directory.
fn run_dirmove(home: &Path, arguments: &[&str], root: &Path) -> Output {
    dirmove_command(home)
        .args(arguments)
        .arg(root)
        .output()
        .expect("the dirmove binary should run")
}

/// Run the binary with the given arguments, writing `input` to its standard input to answer prompts.
fn run_dirmove_with_input(home: &Path, arguments: &[&str], root: &Path, input: &str) -> Output {
    let mut child = dirmove_command(home)
        .args(arguments)
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the dirmove binary should start");
    child
        .stdin
        .take()
        .expect("standard input should be piped")
        .write_all(input.as_bytes())
        .expect("writing the prompt answers should succeed");
    child.wait_with_output().expect("the dirmove binary should run")
}

/// Build a binary invocation that reads its config and keeps its database under `home`.
fn dirmove_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dirmove"));
    command
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env("HOME", home)
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        // Windows resolves the data directory from the known folder API and ignores HOME.
        .env("CLI_TOOLS_DB", home.join(".local/share/cli-tools/cli-tools.redb"))
        .env("FILEFIND_DB", home.join("filefind.db"))
        .env("FILEFIND_CONFIG", home.join("filefind.toml"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    command
}

/// Return whether the name database exists anywhere under `home`.
fn database_exists(home: &TempTree) -> bool {
    home.files().iter().any(|file| file.ends_with("cli-tools.redb"))
}

/// Standard output as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Assert that the process exited successfully, showing its output otherwise.
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "dirmove should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Library with loose episodes for an existing show directory, a nested unpack directory,
/// a hidden directory, and an unrelated file.
fn library_tree() -> TempTree {
    let tree = TempTree::new();
    tree.file_with("Library/Show Alpha/Show.Alpha.S01E00.mkv", "zero");
    tree.file_with("Library/Show.Alpha.S01E01.mkv", "one");
    tree.file_with("Library/Show.Alpha.S01E02.mkv", "two");
    tree.file_with("Library/Movie Night/subs/english.srt", "english");
    tree.file_with("Library/Movie Night/subs/.hidden.nfo", "hidden nfo");
    tree.file_with("Library/Movie Night/subs/forced/forced.srt", "forced");
    tree.file_with("Library/.hidden/Show.Alpha.S01E03.mkv", "hidden");
    tree.file_with("Library/Unrelated.File.mkv", "other");
    tree
}

#[test]
fn dryrun_reports_the_moves_and_changes_nothing() {
    let tree = library_tree();
    let home = TempTree::new();
    let before = tree.snapshot();

    let output = run_dirmove(
        home.path(),
        &[&ARGUMENTS[..], &["--print"]].concat(),
        &tree.join("Library"),
    );

    assert_success(&output);
    assert_eq!(tree.snapshot(), before);
    let printed = stdout(&output);
    assert!(printed.contains("Unpacking: "), "{printed}");
    assert!(printed.contains("Move to: Show Alpha"), "{printed}");
    assert!(
        !printed.contains("S01E03"),
        "hidden files should not be offered:\n{printed}"
    );
}

#[test]
fn run_unpacks_and_moves_files_and_is_idempotent() {
    let tree = library_tree();
    let home = TempTree::new();
    let root = tree.join("Library");

    let first = run_dirmove(home.path(), &ARGUMENTS, &root);
    assert_success(&first);

    let expected = vec![
        "Library/",
        "Library/.hidden/",
        "Library/.hidden/Show.Alpha.S01E03.mkv: hidden",
        "Library/Movie Night/",
        "Library/Movie Night/.hidden.nfo: hidden nfo",
        "Library/Movie Night/english.srt: english",
        "Library/Movie Night/forced/",
        "Library/Movie Night/forced/forced.srt: forced",
        "Library/Show Alpha/",
        "Library/Show Alpha/Show.Alpha.S01E00.mkv: zero",
        "Library/Show Alpha/Show.Alpha.S01E01.mkv: one",
        "Library/Show Alpha/Show.Alpha.S01E02.mkv: two",
        "Library/Unrelated.File.mkv: other",
    ];
    assert_eq!(tree.snapshot(), expected);

    let second = run_dirmove(home.path(), &ARGUMENTS, &root);
    assert_success(&second);
    assert_eq!(tree.snapshot(), expected);
}

#[test]
fn an_existing_file_in_the_target_directory_is_kept_without_force() {
    let tree = library_tree();
    tree.file_with("Library/Show Alpha/Show.Alpha.S01E01.mkv", "already there");
    let home = TempTree::new();

    let output = run_dirmove(home.path(), &ARGUMENTS, &tree.join("Library"));

    assert_success(&output);
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "already there");
    assert_eq!(tree.read("Library/Show.Alpha.S01E01.mkv"), "one");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E02.mkv"), "two");
}

#[test]
fn preview_offers_a_file_to_the_next_match_after_a_collision() {
    let tree = TempTree::with_entries(&["Library/Show/"]);
    tree.file_with("Library/Show.Alpha.S01E01.mkv", "incoming");
    tree.file_with("Library/Show Alpha/Show.Alpha.S01E01.mkv", "existing");
    let home = TempTree::new();
    let before = tree.snapshot();
    let root = tree.join("Library");

    let preview = run_dirmove(home.path(), &["--print", "--files-only"], &root);

    assert_success(&preview);
    let printed = stdout(&preview);
    assert!(printed.lines().any(|line| line.ends_with("Move to: Show")), "{printed}");
    assert!(String::from_utf8_lossy(&preview.stderr).contains("Skipping existing file:"));
    assert_eq!(tree.snapshot(), before);

    let run = run_dirmove(home.path(), &["--auto", "--files-only"], &root);

    assert_success(&run);
    assert_eq!(tree.read("Library/Show/Show.Alpha.S01E01.mkv"), "incoming");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "existing");
}

#[test]
fn unpack_preview_excludes_an_occupied_destination() {
    let tree = TempTree::new();
    tree.file_with("Library/Film/english.srt", "existing");
    tree.file_with("Library/Film/subs/english.srt", "blocked");
    tree.file_with("Library/Film/subs/other.srt", "incoming");
    let home = TempTree::new();
    let before = tree.snapshot();
    let root = tree.join("Library");

    let preview = run_dirmove(
        home.path(),
        &[&ARGUMENTS[..], &["--print", "--verbose"]].concat(),
        &root,
    );

    assert_success(&preview);
    let printed = stdout(&preview).replace('\\', "/");
    assert!(printed.contains("subs/other.srt -> other.srt"), "{printed}");
    assert!(!printed.contains("subs/english.srt -> english.srt"), "{printed}");
    assert!(String::from_utf8_lossy(&preview.stderr).contains("Skipping existing file:"));
    assert_eq!(tree.snapshot(), before);

    let run = run_dirmove(home.path(), &ARGUMENTS, &root);

    assert_success(&run);
    assert_eq!(tree.read("Library/Film/other.srt"), "incoming");
    assert_eq!(tree.read("Library/Film/english.srt"), "existing");
    assert_eq!(tree.read("Library/Film/subs/english.srt"), "blocked");
}

#[test]
fn a_missing_path_is_an_error() {
    let tree = TempTree::new();
    let home = TempTree::new();

    let output = run_dirmove(home.path(), &ARGUMENTS, &tree.join("does not exist"));

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not exist"));
    assert_eq!(tree.files(), Vec::<String>::new());
}

#[test]
fn dryrun_does_not_create_the_name_database() {
    let tree = library_tree();
    let home = TempTree::new();

    let output = run_dirmove(
        home.path(),
        &[&ARGUMENTS[..], &["--print"]].concat(),
        &tree.join("Library"),
    );

    assert_success(&output);
    assert!(!database_exists(&home), "{:?}", home.files());
}

#[test]
fn database_command_reports_a_missing_database_without_creating_it() {
    let home = TempTree::new();

    let output = dirmove_command(home.path())
        .arg("database")
        .output()
        .expect("the dirmove binary should run");

    assert_success(&output);
    assert!(stdout(&output).contains("No database at"), "{}", stdout(&output));
    assert!(!database_exists(&home), "{:?}", home.files());
}

#[test]
fn database_command_lists_the_directory_names_a_run_stored() {
    let tree = library_tree();
    let home = TempTree::new();
    assert_success(&run_dirmove(home.path(), &ARGUMENTS, &tree.join("Library")));
    assert!(database_exists(&home), "{:?}", home.files());

    let output = dirmove_command(home.path())
        .arg("db")
        .output()
        .expect("the dirmove binary should run");

    assert_success(&output);
    let printed = stdout(&output);
    assert!(printed.contains("Database entries: "), "{printed}");
    assert!(printed.contains("  Show Alpha"), "{printed}");
    assert!(printed.contains("  Movie Night"), "{printed}");
}

#[test]
fn create_mode_groups_loose_files_into_a_new_directory() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show.Name.S01E01.mkv", "one");
    tree.file_with("Inbox/Show.Name.S01E02.mkv", "two");
    tree.file_with("Inbox/Show.Name.S01E03.mkv", "three");
    tree.file_with("Inbox/Unrelated.mkv", "other");
    let home = TempTree::new();

    let output = run_dirmove(home.path(), &["--auto", "--create"], &tree.join("Inbox"));

    assert_success(&output);
    assert_eq!(
        tree.snapshot(),
        vec![
            "Inbox/",
            "Inbox/Show Name/",
            "Inbox/Show Name/Show.Name.S01E01.mkv: one",
            "Inbox/Show Name/Show.Name.S01E02.mkv: two",
            "Inbox/Show Name/Show.Name.S01E03.mkv: three",
            "Inbox/Unrelated.mkv: other",
        ]
    );
}

#[test]
fn files_move_to_the_output_root_that_has_the_matching_directory() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "one");
    tree.dir("First Library/Other Show");
    tree.dir("Second Library/Show Alpha");
    let home = TempTree::new();

    let output = run_dirmove(
        home.path(),
        &[
            "--auto",
            "--output",
            &tree.join("First Library").to_string_lossy(),
            "--output",
            &tree.join("Second Library").to_string_lossy(),
        ],
        &tree.join("Inbox"),
    );

    assert_success(&output);
    assert_eq!(tree.read("Second Library/Show Alpha/Show.Alpha.S01E01.mkv"), "one");
    assert!(!tree.exists("Inbox/Show.Alpha.S01E01.mkv"));
}

#[test]
fn force_merge_leaves_later_episode_in_its_source() {
    let tree = TempTree::new();
    tree.file_with("First/Show/episode.mkv", "first episode");
    tree.file_with("Second/Show/episode.mkv", "second episode");
    tree.file_with("First/Show/replace.mkv", "replacement");
    tree.file_with("First/Show/Season/episode.mkv", "first nested episode");
    tree.file_with("Second/Show/Season/episode.mkv", "second nested episode");
    tree.file_with("Second/Show/Season/bonus.mkv", "nested bonus");
    tree.file_with("Library/Show/replace.mkv", "pre-existing destination");
    let home = TempTree::new();

    let output = dirmove_command(home.path())
        .args(["--auto", "--force", "--output"])
        .arg(tree.join("Library"))
        .args([tree.join("First"), tree.join("Second")])
        .output()
        .unwrap();

    assert_success(&output);
    assert!(stdout(&output).contains("2 directories"), "{}", stdout(&output));
    assert_eq!(tree.read("Library/Show/episode.mkv"), "first episode");
    assert_eq!(tree.read("Second/Show/episode.mkv"), "second episode");
    assert_eq!(tree.read("Library/Show/replace.mkv"), "replacement");
    assert_eq!(tree.read("Library/Show/Season/episode.mkv"), "first nested episode");
    assert_eq!(tree.read("Second/Show/Season/episode.mkv"), "second nested episode");
    assert_eq!(tree.read("Library/Show/Season/bonus.mkv"), "nested bonus");
    assert!(!tree.exists("Second/Show/Season/bonus.mkv"));
    assert!(!tree.exists("First/Show"));
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(
        warnings.contains("another entry in this merge has the same destination"),
        "{warnings}"
    );
}

#[test]
fn files_only_leaves_matching_input_directories_in_place() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show Alpha/Show.Alpha.S01E01.mkv", "nested");
    tree.file_with("Inbox/Show.Alpha.S01E02.mkv", "loose");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();
    let output_argument = tree.join("Library").to_string_lossy().into_owned();

    let output = run_dirmove(
        home.path(),
        &["--auto", "--files-only", "--output", &output_argument],
        &tree.join("Inbox"),
    );

    assert_success(&output);
    assert_eq!(tree.read("Inbox/Show Alpha/Show.Alpha.S01E01.mkv"), "nested");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E02.mkv"), "loose");

    let without_files_only = run_dirmove(
        home.path(),
        &["--auto", "--output", &output_argument],
        &tree.join("Inbox"),
    );

    assert_success(&without_files_only);
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "nested");
    assert!(!tree.exists("Inbox/Show Alpha"));
}

#[test]
fn moves_and_unpacks_move_the_entries_of_an_existing_filefind_index() {
    let tree = library_tree();
    let home = TempTree::new();
    let indexed = [
        "Library/Show Alpha",
        "Library/Show Alpha/Show.Alpha.S01E00.mkv",
        "Library/Show.Alpha.S01E01.mkv",
        "Library/Show.Alpha.S01E02.mkv",
        "Library/Movie Night",
        "Library/Movie Night/subs",
        "Library/Movie Night/subs/english.srt",
        "Library/Movie Night/subs/forced",
        "Library/Movie Night/subs/forced/forced.srt",
        "Library/Unrelated.File.mkv",
    ]
    .map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let output = run_dirmove(home.path(), &ARGUMENTS, &tree.join("Library"));

    assert_success(&output);
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "Library/Movie Night",
            "Library/Movie Night/english.srt",
            "Library/Movie Night/forced",
            "Library/Movie Night/forced/forced.srt",
            "Library/Show Alpha",
            "Library/Show Alpha/Show.Alpha.S01E00.mkv",
            "Library/Show Alpha/Show.Alpha.S01E01.mkv",
            "Library/Show Alpha/Show.Alpha.S01E02.mkv",
            "Library/Unrelated.File.mkv",
        ]
    );
}

#[cfg(unix)]
#[test]
fn moves_and_unpacks_update_an_index_seeded_through_a_symlink_root() {
    let tree = library_tree();
    let home = TempTree::new();
    let alias_parent = TempTree::new();
    let alias_root = alias_parent.join("alias");
    symlink(tree.path(), &alias_root).expect("symlink to tree root should be created");

    assert_moves_update_an_index_seeded_through(&tree, &home, &alias_root);
}

#[cfg(windows)]
#[test]
fn moves_and_unpacks_update_an_index_seeded_through_a_junction_root() {
    let tree = library_tree();
    let home = TempTree::new();
    let alias_parent = TempTree::new();
    let alias_root = alias_parent.join("alias");
    create_junction(tree.path(), &alias_root);

    assert_moves_update_an_index_seeded_through(&tree, &home, &alias_root);
}

/// Seed an index through `alias_root`, an alias of the root of `tree`, run the binary on the real tree,
/// and assert that the moves and the unpack reached both the tree and the index.
fn assert_moves_update_an_index_seeded_through(tree: &TempTree, home: &TempTree, alias_root: &Path) {
    let indexed = [
        "Library/Show Alpha",
        "Library/Show Alpha/Show.Alpha.S01E00.mkv",
        "Library/Show.Alpha.S01E01.mkv",
        "Library/Show.Alpha.S01E02.mkv",
        "Library/Movie Night",
        "Library/Movie Night/subs",
        "Library/Movie Night/subs/english.srt",
        "Library/Movie Night/subs/forced",
        "Library/Movie Night/subs/forced/forced.srt",
        "Library/Unrelated.File.mkv",
    ]
    .map(|relative| alias_root.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), alias_root, &indexed);

    let output = run_dirmove(home.path(), &ARGUMENTS, &tree.join("Library"));

    assert_success(&output);
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "one");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E02.mkv"), "two");
    assert_eq!(tree.read("Library/Movie Night/english.srt"), "english");
    assert_eq!(tree.read("Library/Movie Night/forced/forced.srt"), "forced");
    assert!(!tree.exists("Library/Movie Night/subs"));
    assert_eq!(
        index.indexed_paths(),
        vec![
            "Library/Movie Night",
            "Library/Movie Night/english.srt",
            "Library/Movie Night/forced",
            "Library/Movie Night/forced/forced.srt",
            "Library/Show Alpha",
            "Library/Show Alpha/Show.Alpha.S01E00.mkv",
            "Library/Show Alpha/Show.Alpha.S01E01.mkv",
            "Library/Show Alpha/Show.Alpha.S01E02.mkv",
            "Library/Unrelated.File.mkv",
        ]
    );
}

#[test]
fn force_move_of_hard_linked_file_removes_source_and_updates_index() {
    let tree = TempTree::new();
    tree.file_with("Library/Show Alpha/Show.Alpha.S01E01.mkv", "same inode bytes");
    std::fs::hard_link(
        tree.join("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        tree.join("Library/Show.Alpha.S01E01.mkv"),
    )
    .expect("hard link should be created");
    let home = TempTree::new();
    let index = IndexFixture::create(
        &home.join("filefind.db"),
        tree.path(),
        &[
            tree.join("Library/Show Alpha"),
            tree.join("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
            tree.join("Library/Show.Alpha.S01E01.mkv"),
        ],
    );

    let output = run_dirmove(home.path(), &["--auto", "--force"], &tree.join("Library"));

    assert_success(&output);
    assert!(
        !tree.exists("Library/Show.Alpha.S01E01.mkv"),
        "a forced move must remove the hard linked source"
    );
    assert_eq!(
        tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        "same inode bytes"
    );
    assert_eq!(
        index.indexed_paths(),
        vec!["Library/Show Alpha", "Library/Show Alpha/Show.Alpha.S01E01.mkv",]
    );
}

#[test]
fn two_directories_with_the_same_name_end_up_merged_into_one() {
    let tree = TempTree::new();
    tree.file_with("Library/Show.Name/a.mkv", "a");
    tree.file_with("Library/Show Name/b.mkv", "b");
    tree.file_with("Library/Show.Name.S01E01.mkv", "episode");
    let home = TempTree::new();

    let output = run_dirmove(home.path(), &["--auto"], &tree.join("Library"));

    assert_success(&output);
    let snapshot = tree.snapshot();
    let directories: Vec<&String> = snapshot
        .iter()
        .filter(|entry| entry.ends_with('/') && entry.as_str() != "Library/")
        .collect();
    assert_eq!(directories.len(), 1, "{snapshot:?}\n{}", stdout(&output));
    let show = directories[0];
    for content in ["a.mkv: a", "b.mkv: b", "Show.Name.S01E01.mkv: episode"] {
        assert!(
            snapshot.contains(&format!("{show}{content}")),
            "{content} missing from {show}: {snapshot:?}"
        );
    }
}

#[test]
fn create_mode_dryrun_does_not_offer_files_a_custom_mapping_already_took() {
    let tree = TempTree::new();
    for number in 1..=3 {
        tree.file_with(&format!("Library/Alpha.Beta.Clip{number}.mkv"), "clip");
    }
    let home = TempTree::new();
    let arguments = ["--create", "--auto", "--map", "alpha:Mapped"];

    let dryrun = run_dirmove(
        home.path(),
        &[&arguments[..], &["--print"]].concat(),
        &tree.join("Library"),
    );

    assert_success(&dryrun);
    let printed = stdout(&dryrun);
    assert!(printed.contains("(custom mapping)"), "{printed}");
    assert_eq!(
        printed.matches("Alpha.Beta.Clip1.mkv").count(),
        1,
        "the dry run offered a prefix group for files the custom mapping took:\n{printed}"
    );

    let real = run_dirmove(home.path(), &arguments, &tree.join("Library"));

    assert_success(&real);
    assert_eq!(
        stdout(&real).matches("Alpha.Beta.Clip1.mkv").count(),
        1,
        "{}",
        stdout(&real)
    );
    assert_eq!(tree.files().len(), 3);
    assert!(tree.exists("Library/Mapped/Alpha.Beta.Clip1.mkv"));
}

#[test]
fn unpack_and_merge_skip_directories_with_actively_locked_files() {
    let tree = TempTree::new();
    let locked_unpack_file = tree.file_with("Library/Show/subs/locked.srt", "locked sub");
    let locked_merge_file = tree.file_with("Inbox/Show Alpha/locked.mkv", "locked vid");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();
    let db_path = home.join(".local/share/cli-tools/cli-tools.redb");

    let store = ActiveLockStore::open_at(db_path, "vconvert").expect("open lock store");
    let _guard = match store
        .try_acquire(&[locked_unpack_file, locked_merge_file], "convert")
        .expect("acquire locks")
    {
        AcquireOutcome::Acquired(guard) => guard,
        AcquireOutcome::AlreadyLocked(info) => panic!("unexpected lock: {info:?}"),
    };

    let output = dirmove_command(home.path())
        .args(["--auto", "--recurse", "--unpack", "subs", "--output"])
        .arg(tree.join("Library"))
        .arg(tree.join("Library"))
        .arg(tree.join("Inbox"))
        .output()
        .expect("dirmove should run");

    assert_success(&output);
    assert!(
        tree.exists("Library/Show/subs/locked.srt"),
        "unpack must skip a directory holding an actively locked file: {:?}",
        tree.snapshot()
    );
    assert!(
        tree.exists("Inbox/Show Alpha/locked.mkv"),
        "merge must skip a directory holding an actively locked file: {:?}",
        tree.snapshot()
    );
}

#[test]
fn file_moves_skip_actively_locked_files_and_move_the_rest() {
    let tree = TempTree::new();
    let locked_file = tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "locked");
    tree.file_with("Inbox/Show.Alpha.S01E02.mkv", "two");
    tree.file_with("Inbox/Show.Alpha.S01E03.mkv", "three");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();
    let db_path = home.join(".local/share/cli-tools/cli-tools.redb");
    let store = ActiveLockStore::open_at(db_path, "vconvert").expect("open lock store");
    let AcquireOutcome::Acquired(_guard) = store
        .try_acquire(std::slice::from_ref(&locked_file), "convert")
        .expect("acquire lock")
    else {
        panic!("the locked file should be free before the run");
    };

    let output = run_dirmove(
        home.path(),
        &["--auto", "--output", &tree.join("Library").to_string_lossy()],
        &tree.join("Inbox"),
    );

    assert_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Skipping locked file (held by vconvert"), "{stderr}");
    assert_eq!(tree.read("Inbox/Show.Alpha.S01E01.mkv"), "locked");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E02.mkv"), "two");
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E03.mkv"), "three");
}

#[test]
fn two_same_basename_sources_cannot_bypass_foreign_destination_lease_under_force() {
    let tree = TempTree::new();
    tree.file_with("InboxA/Show.Alpha.S01E01.mkv", "first");
    tree.file_with("InboxB/Show.Alpha.S01E01.mkv", "second");
    let target = tree.file_with("Library/Show Alpha/Show.Alpha.S01E01.mkv", "held by worker");
    let home = TempTree::new();

    let indexed = [
        "InboxA/Show.Alpha.S01E01.mkv",
        "InboxB/Show.Alpha.S01E01.mkv",
        "Library/Show Alpha",
        "Library/Show Alpha/Show.Alpha.S01E01.mkv",
    ]
    .map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let db_path = home.join(".local/share/cli-tools/cli-tools.redb");
    let store = ActiveLockStore::open_at(db_path, "vconvert").expect("open lock store");
    let AcquireOutcome::Acquired(guard) = store
        .try_acquire(std::slice::from_ref(&target), "convert")
        .expect("acquire destination lock")
    else {
        panic!("destination should be free before the run");
    };

    let blocked = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--files-only",
            "--output",
            &tree.join("Library").to_string_lossy(),
        ])
        .args([tree.join("InboxA"), tree.join("InboxB")])
        .output()
        .expect("dirmove should run");
    assert_success(&blocked);
    assert_eq!(tree.read("InboxA/Show.Alpha.S01E01.mkv"), "first");
    assert_eq!(tree.read("InboxB/Show.Alpha.S01E01.mkv"), "second");
    assert_eq!(
        tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        "held by worker",
        "foreign destination lease must block every candidate targeting it:\n{}",
        stdout(&blocked)
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "InboxA/Show.Alpha.S01E01.mkv",
            "InboxB/Show.Alpha.S01E01.mkv",
            "Library/Show Alpha",
            "Library/Show Alpha/Show.Alpha.S01E01.mkv",
        ]
    );

    // Releasing the foreign lease allows one eligible candidate to move while keeping the second source intact.
    drop(guard);
    let released = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--files-only",
            "--output",
            &tree.join("Library").to_string_lossy(),
        ])
        .args([tree.join("InboxA"), tree.join("InboxB")])
        .output()
        .expect("dirmove should run after lease release");
    assert_success(&released);
    assert!(!tree.exists("InboxA/Show.Alpha.S01E01.mkv"));
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "first");
    assert_eq!(tree.read("InboxB/Show.Alpha.S01E01.mkv"), "second");
}

#[test]
fn custom_and_normal_matches_under_force_do_not_overwrite_same_run_destination() {
    let tree = TempTree::new();
    tree.file_with("InboxA/Show.Alpha.S01E01.mkv", "first copy");
    tree.file_with("InboxB/Show.Alpha.S01E01.mkv", "second copy");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();

    let indexed = [
        "InboxA/Show.Alpha.S01E01.mkv",
        "InboxB/Show.Alpha.S01E01.mkv",
        "Library/Show Alpha",
    ]
    .map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let dryrun = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--files-only",
            "--print",
            "--output",
            &tree.join("Library").to_string_lossy(),
            "--map",
            "S01E01:Show Alpha",
        ])
        .args([tree.join("InboxA"), tree.join("InboxB")])
        .output()
        .expect("dirmove dryrun should run");

    assert_success(&dryrun);
    let dryrun_stdout = stdout(&dryrun);
    assert_eq!(
        dryrun_stdout.matches("Would move 1 file").count(),
        1,
        "dryrun should not plan a second move over the claimed destination:\n{dryrun_stdout}"
    );
    assert_eq!(tree.read("InboxA/Show.Alpha.S01E01.mkv"), "first copy");
    assert_eq!(tree.read("InboxB/Show.Alpha.S01E01.mkv"), "second copy");
    assert!(!tree.exists("Library/Show Alpha/Show.Alpha.S01E01.mkv"));

    let output = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--files-only",
            "--output",
            &tree.join("Library").to_string_lossy(),
            "--map",
            "S01E01:Show Alpha",
        ])
        .args([tree.join("InboxA"), tree.join("InboxB")])
        .output()
        .expect("dirmove should run");

    assert_success(&output);
    assert!(!tree.exists("InboxA/Show.Alpha.S01E01.mkv"));
    assert_eq!(
        tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        "first copy",
        "second pass must not overwrite the file moved in the first pass:\n{}",
        stdout(&output)
    );
    assert_eq!(
        tree.read("InboxB/Show.Alpha.S01E01.mkv"),
        "second copy",
        "second source should remain intact when its destination was claimed earlier in the run"
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "InboxB/Show.Alpha.S01E01.mkv",
            "Library/Show Alpha",
            "Library/Show Alpha/Show.Alpha.S01E01.mkv",
        ]
    );
}

#[test]
fn directory_merge_and_loose_file_pass_under_force_do_not_overwrite_same_run_destination() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show Alpha/Show.Alpha.S01E01.mkv", "from directory merge");
    tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "from loose file");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();

    let indexed = [
        "Inbox/Show Alpha",
        "Inbox/Show Alpha/Show.Alpha.S01E01.mkv",
        "Inbox/Show.Alpha.S01E01.mkv",
        "Library/Show Alpha",
    ]
    .map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let dryrun = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--print",
            "--output",
            &tree.join("Library").to_string_lossy(),
        ])
        .arg(tree.join("Inbox"))
        .output()
        .expect("dirmove dryrun should run");
    assert_success(&dryrun);
    let dryrun_stdout = stdout(&dryrun);
    assert!(
        !dryrun_stdout.contains("Would move 1 file"),
        "dryrun loose-file pass must not plan moving over destination claimed by directory merge:\n{dryrun_stdout}"
    );

    let output = dirmove_command(home.path())
        .args(["--auto", "--force", "--output", &tree.join("Library").to_string_lossy()])
        .arg(tree.join("Inbox"))
        .output()
        .expect("dirmove should run");
    assert_success(&output);

    assert!(!tree.exists("Inbox/Show Alpha"));
    assert_eq!(
        tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        "from directory merge",
        "loose-file pass must not overwrite file moved by directory merge:\n{}",
        stdout(&output)
    );
    assert_eq!(
        tree.read("Inbox/Show.Alpha.S01E01.mkv"),
        "from loose file",
        "loose file must stay intact when destination was claimed by directory merge"
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "Inbox/Show.Alpha.S01E01.mkv",
            "Library/Show Alpha",
            "Library/Show Alpha/Show.Alpha.S01E01.mkv",
        ]
    );
}

#[test]
fn declined_directory_merge_does_not_block_loose_file_move() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show Alpha/Show.Alpha.S01E01.mkv", "from directory merge");
    tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "from loose file");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();

    let output = run_dirmove_with_input(
        home.path(),
        &["--force", "--output", &tree.join("Library").to_string_lossy()],
        &tree.join("Inbox"),
        "n\ny\n",
    );
    assert_success(&output);
    assert_eq!(
        tree.read("Inbox/Show Alpha/Show.Alpha.S01E01.mkv"),
        "from directory merge"
    );
    assert!(!tree.exists("Inbox/Show.Alpha.S01E01.mkv"));
    assert_eq!(tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"), "from loose file");
}

#[test]
fn unpack_prompt_lists_the_directories_and_declining_changes_nothing() {
    let tree = TempTree::new();
    tree.file_with("Library/Movie Night/subs/english.srt", "english");
    let home = TempTree::new();
    let before = tree.snapshot();

    let output = run_dirmove_with_input(
        home.path(),
        &["--recurse", "--unpack", "subs"],
        &tree.join("Library"),
        "n\n",
    );

    assert_success(&output);
    assert_eq!(tree.snapshot(), before);
    let printed = stdout(&output).replace('\\', "/");
    assert!(printed.contains("Directories to unpack:"), "{printed}");
    assert!(printed.contains("  Movie Night/subs"), "{printed}");
    assert!(printed.contains("Unpack 1 directory?"), "{printed}");
}

#[test]
fn force_unpacks_without_asking() {
    let tree = TempTree::new();
    tree.file_with("Library/Movie Night/subs/english.srt", "english");
    let home = TempTree::new();

    let output = run_dirmove_with_input(
        home.path(),
        &["--force", "--recurse", "--unpack", "subs"],
        &tree.join("Library"),
        "n\n",
    );

    assert_success(&output);
    let printed = stdout(&output);
    assert!(!printed.contains("Unpack 1 directory?"), "{printed}");
    assert!(!printed.contains("Directories to unpack:"), "{printed}");
    assert_eq!(
        tree.snapshot(),
        vec![
            "Library/",
            "Library/Movie Night/",
            "Library/Movie Night/english.srt: english",
        ]
    );
}

#[test]
fn refuses_moves_when_legacy_sqlite_lock_holder_is_active() {
    let tree = TempTree::new();
    tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "episode");
    tree.dir("Library/Show Alpha");
    let home = TempTree::new();
    let legacy_path = home.join(".local/share/cli-tools/cli-tools.db");
    std::fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed();
    let pid = std::process::id();
    let connection = Connection::open(&legacy_path).unwrap();
    connection
        .execute_batch(
            r"
            CREATE TABLE active_locks (
                canonical_path TEXT PRIMARY KEY,
                owner_id TEXT NOT NULL,
                tool TEXT NOT NULL,
                operation TEXT NOT NULL,
                pid INTEGER NOT NULL,
                hostname TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                heartbeat_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            ",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO active_locks VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                "/videos/active.mkv",
                format!("remote-host:{pid}:1"),
                "vconvert",
                "convert",
                i64::from(pid),
                "remote-host",
                now,
                now,
                now + 120
            ],
        )
        .unwrap();
    drop(connection);

    let output = run_dirmove(
        home.path(),
        &["--auto", "--output", &tree.join("Library").to_string_lossy()],
        &tree.join("Inbox"),
    );

    assert!(
        !output.status.success(),
        "dirmove must fail closed when a legacy v14 worker holds a live lock"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("legacy v14 worker"),
        "expected actionable legacy worker error, got: {combined}"
    );
    assert!(
        tree.exists("Inbox/Show.Alpha.S01E01.mkv"),
        "no files should be moved when cutover guard rejects the run"
    );
}

#[test]
fn db_list_reports_pending_migration_without_mutating_and_migrate_imports_names() {
    let home = TempTree::new();
    let db_dir = home.join(".local/share/cli-tools");
    std::fs::create_dir_all(&db_dir).unwrap();
    let legacy_path = db_dir.join("cli-tools.db");
    let redb_path = db_dir.join("cli-tools.redb");

    let connection = Connection::open(&legacy_path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_migrations VALUES ('dirmove_names', 1);
             CREATE TABLE directory_names (normalized_name TEXT PRIMARY KEY, display_name TEXT NOT NULL);
             INSERT INTO directory_names VALUES ('showalpha', 'Show.Alpha');",
        )
        .unwrap();
    drop(connection);

    // Another component already created cli-tools.redb.
    // Dirmove db list must still report pending migration.
    let database = cli_tools_db::store::open_at(&redb_path).unwrap();
    cli_tools_db::store::migrate_component(&database, "visaparse", 1, |_txn, _ver| Ok(())).unwrap();
    drop(database);
    let redb_bytes_before = std::fs::read(&redb_path).unwrap();

    let list_before = dirmove_command(home.path())
        .args(["db", "list"])
        .output()
        .expect("dirmove db list should run");
    assert!(
        !list_before.status.success(),
        "dirmove db list should report pending migration instead of empty database"
    );
    let list_stderr = String::from_utf8_lossy(&list_before.stderr);
    assert!(
        list_stderr.contains("dirmove database migrate"),
        "expected actionable migration command, got: {list_stderr}"
    );
    assert_eq!(
        std::fs::read(&redb_path).unwrap(),
        redb_bytes_before,
        "dirmove db list must not mutate cli-tools.redb"
    );

    let migrate_output = dirmove_command(home.path())
        .args(["db", "migrate"])
        .output()
        .expect("dirmove db migrate should run");
    assert!(
        migrate_output.status.success(),
        "dirmove db migrate failed: {}",
        String::from_utf8_lossy(&migrate_output.stderr)
    );
    let migrate_stdout = String::from_utf8_lossy(&migrate_output.stdout);
    assert!(migrate_stdout.contains("1 directory name(s)"), "{migrate_stdout}");

    let list_after = dirmove_command(home.path())
        .args(["db", "list"])
        .output()
        .expect("dirmove db list should run after migration");
    assert!(list_after.status.success(), "{list_after:?}");
    let after_stdout = String::from_utf8_lossy(&list_after.stdout);
    assert!(after_stdout.contains("Show.Alpha"), "{after_stdout}");
}

#[test]
fn preserves_legacy_vconvert_pending_jobs_when_moving_files_before_first_vconvert_run() {
    let home = TempTree::new();
    let tree = TempTree::with_entries(&["Inbox/Show.Alpha.S01E01.mkv", "Library/Show.Alpha/"]);
    let canonical_tree = dunce::canonicalize(tree.path()).unwrap();
    let source_file = canonical_tree.join("Inbox").join("Show.Alpha.S01E01.mkv");
    let expected_dest = canonical_tree
        .join("Library")
        .join("Show.Alpha")
        .join("Show.Alpha.S01E01.mkv");

    let db_dir = home.join(".local/share/cli-tools");
    std::fs::create_dir_all(&db_dir).unwrap();
    let legacy_path = db_dir.join("cli-tools.db");
    let redb_path = db_dir.join("cli-tools.redb");

    let connection = Connection::open(&legacy_path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations (component TEXT PRIMARY KEY, version INTEGER NOT NULL);
             INSERT INTO schema_migrations VALUES ('vconvert_pending', 1);
             CREATE TABLE pending_files (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 full_path TEXT NOT NULL UNIQUE,
                 extension TEXT NOT NULL,
                 codec TEXT NOT NULL,
                 bitrate_kbps INTEGER NOT NULL,
                 size_bytes INTEGER NOT NULL,
                 duration REAL NOT NULL,
                 width INTEGER NOT NULL,
                 height INTEGER NOT NULL,
                 frames_per_second REAL NOT NULL,
                 action TEXT NOT NULL,
                 created_time INTEGER NOT NULL DEFAULT 0,
                 modified_time INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO pending_files (
                 full_path, extension, codec, bitrate_kbps, size_bytes, duration, width, height, frames_per_second, action
             ) VALUES (?1, 'mkv', 'h264', 8500, 4096, 90.0, 1920, 1080, 24.0, 'convert')",
            [source_file.to_string_lossy().as_ref()],
        )
        .unwrap();
    drop(connection);

    let output = run_dirmove(
        home.path(),
        &["--auto", "--output", &tree.join("Library").to_string_lossy()],
        &tree.join("Inbox"),
    );
    assert!(
        output.status.success(),
        "dirmove failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(expected_dest.is_file());

    let redb = cli_tools_db::store::open_read_only_at(&redb_path)
        .unwrap()
        .expect("cli-tools.redb should be created");
    let read_txn = redb.begin_read().unwrap();
    let table = read_txn.open_table(PENDING_FILES_TABLE).unwrap();
    let mut paths: Vec<String> = table
        .iter()
        .unwrap()
        .map(|entry| entry.unwrap().0.value().to_owned())
        .collect();
    paths.sort();
    assert_eq!(paths, vec![expected_dest.to_string_lossy().into_owned()]);
}

#[test]
fn force_mode_shares_destination_reservations_across_unpack_prefix_merge_and_file_match() {
    let home = TempTree::new();
    let tree = TempTree::new();
    tree.file_with("Library/Studio Show Alpha/Show.Alpha.S01E01.mkv", "from studio");
    tree.dir("Library/Show Alpha");
    tree.file_with("Inbox/Show.Alpha.S01E01.mkv", "from inbox");

    let indexed = [
        "Library/Studio Show Alpha",
        "Library/Studio Show Alpha/Show.Alpha.S01E01.mkv",
        "Library/Show Alpha",
        "Inbox/Show.Alpha.S01E01.mkv",
    ]
    .map(|relative| tree.join(relative));
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &indexed);

    let dryrun = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--print",
            "--ignore",
            "Studio",
            "--output",
            &tree.join("Library").to_string_lossy(),
        ])
        .arg(tree.join("Inbox"))
        .output()
        .expect("dirmove dryrun should run");
    assert_success(&dryrun);
    assert_eq!(
        tree.read("Library/Studio Show Alpha/Show.Alpha.S01E01.mkv"),
        "from studio"
    );
    assert_eq!(tree.read("Inbox/Show.Alpha.S01E01.mkv"), "from inbox");
    assert!(!tree.exists("Library/Show Alpha/Show.Alpha.S01E01.mkv"));

    let output = dirmove_command(home.path())
        .args([
            "--auto",
            "--force",
            "--ignore",
            "Studio",
            "--output",
            &tree.join("Library").to_string_lossy(),
        ])
        .arg(tree.join("Inbox"))
        .output()
        .expect("dirmove should run");
    assert_success(&output);
    assert_eq!(
        tree.read("Library/Show Alpha/Show.Alpha.S01E01.mkv"),
        "from studio",
        "file-match pass must not overwrite file claimed by prefix merge:\n{}",
        stdout(&output)
    );
    assert_eq!(
        tree.read("Inbox/Show.Alpha.S01E01.mkv"),
        "from inbox",
        "conflicting inbox file must remain intact:\n{}",
        stdout(&output)
    );
    assert!(!tree.exists("Library/Studio Show Alpha/Show.Alpha.S01E01.mkv"));

    let after_index = index.indexed_paths();
    assert!(
        after_index
            .iter()
            .any(|path| path == "Library/Show Alpha/Show.Alpha.S01E01.mkv")
    );
    assert!(after_index.iter().any(|path| path == "Inbox/Show.Alpha.S01E01.mkv"));
    assert!(
        !after_index
            .iter()
            .any(|path| path == "Library/Studio Show Alpha/Show.Alpha.S01E01.mkv")
    );

    // Unpack + file-match in the same run must also share reservations.
    let unpack_tree = TempTree::new();
    unpack_tree.file_with("Show Alpha/subs/Show.Alpha.S01E01.srt", "from unpack");
    unpack_tree.file_with("Show.Alpha.S01E01.srt", "from root");

    let unpack_output = dirmove_command(home.path())
        .args(["--auto", "--force", "--recurse", "--unpack", "subs"])
        .arg(unpack_tree.path())
        .output()
        .expect("dirmove unpack run should execute");
    assert_success(&unpack_output);
    assert_eq!(
        unpack_tree.read("Show Alpha/Show.Alpha.S01E01.srt"),
        "from unpack",
        "file-match pass must not overwrite file claimed by unpack:\n{}",
        stdout(&unpack_output)
    );
    assert_eq!(unpack_tree.read("Show.Alpha.S01E01.srt"), "from root");
}

#[test]
fn unpack_processes_unique_files_from_sibling_candidates_without_self_lock_conflict() {
    let home = TempTree::new();
    let tree = TempTree::new();
    tree.file_with("subs/shared.srt", "from subs");
    tree.file_with("extras/shared.srt", "from extras");
    tree.file_with("extras/commentary.srt", "unique commentary");

    let output = dirmove_command(home.path())
        .args(["--auto", "--force", "--unpack", "subs", "--unpack", "extras"])
        .arg(tree.path())
        .output()
        .expect("dirmove unpack should run");
    assert_success(&output);

    let out = stdout(&output);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        !err.contains("Skipping locked directory"),
        "unpack must not conflict with its own earlier candidate lease:\n{err}"
    );
    assert_eq!(
        tree.read("commentary.srt"),
        "unique commentary",
        "unique file in second unpack directory must be unpacked:\n{out}"
    );
    assert!(tree.exists("shared.srt"));
    // Exactly one of the colliding shared.srt files moved and the other stayed intact.
    let remaining_subs = tree.exists("subs/shared.srt");
    let remaining_extras = tree.exists("extras/shared.srt");
    assert_ne!(
        remaining_subs, remaining_extras,
        "one colliding shared.srt must remain untouched instead of being overwritten:\n{out}"
    );

    // An external competing lease on a candidate's target must still skip that candidate.
    let locked_tree = TempTree::new();
    locked_tree.file_with("subs/blocked.srt", "locked");
    let db_path = home.join(".local/share/cli-tools/cli-tools.redb");
    let external_store = cli_tools_db::locks::ActiveLockStore::open_at(db_path, "external-tool").unwrap();
    let canonical_target = std::fs::canonicalize(locked_tree.path()).unwrap().join("blocked.srt");
    let _external_guard = external_store.try_acquire(&[canonical_target], "test-lock").unwrap();

    let blocked = dirmove_command(home.path())
        .args(["--auto", "--force", "--unpack", "subs"])
        .arg(locked_tree.path())
        .output()
        .expect("dirmove unpack with external lock should run");
    assert_success(&blocked);
    let blocked_err = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        blocked_err.contains("Skipping locked directory"),
        "external competing lease must still be respected:\n{blocked_err}"
    );
    assert!(locked_tree.exists("subs/blocked.srt"));
}

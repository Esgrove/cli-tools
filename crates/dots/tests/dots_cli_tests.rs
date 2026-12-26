//! End to end tests for the `dots` binary on nested directory trees.
//!
//! Each test runs the compiled binary against a temporary tree and asserts the whole tree afterwards.
//! The binary runs with an empty `CLI_TOOLS_CONFIG`,
//! so it reads no user config and uses the built-in defaults.
//! The filefind index variables point at the empty home directory too, so no run touches the user's index.

use std::path::Path;
use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;
use filefind_common::test_support::IndexFixture;

/// Run the binary with the given arguments and an empty home directory.
fn run_dots(home: &Path, arguments: &[&str], root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dots"))
        .args(arguments)
        .arg(root)
        .env_remove("CARGO_MANIFEST_DIR")
        .env("HOME", home)
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        .env("NO_COLOR", "1")
        .env("FILEFIND_DB", home.join("filefind.db"))
        .env("FILEFIND_CONFIG", home.join("filefind.toml"))
        .output()
        .expect("the dots binary should run")
}

/// Standard output as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Assert that the process exited successfully, showing its output otherwise.
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "dots should succeed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Library tree with unformatted names at several depths, a hidden directory, and formatted names.
fn library_tree() -> TempTree {
    let tree = TempTree::new();
    tree.file_with("library/top level file.txt", "top");
    tree.file_with("library/show name/some episode one.mkv", "one");
    tree.file_with("library/show name/season one/another_episode two.mkv", "two");
    tree.file_with("library/show name/season one/extras/behind the scenes.mp4", "extras");
    tree.file_with("library/show name/season one/Already.Formatted.mkv", "formatted");
    tree.file_with("library/.hidden dir/secret file.mkv", "secret");
    tree.dir("library/empty dir");
    tree
}

#[test]
fn dryrun_reports_the_renames_and_changes_nothing() {
    let tree = library_tree();
    let home = TempTree::new();
    let before = tree.snapshot();

    let output = run_dots(home.path(), &["--recurse", "--print"], &tree.join("library"));

    assert_success(&output);
    assert_eq!(tree.snapshot(), before);
    let printed = stdout(&output);
    assert!(printed.contains("Dryrun: would have renamed 4 files"), "{printed}");
    assert!(
        !printed.contains("secret"),
        "hidden files should not be listed:\n{printed}"
    );
}

#[test]
fn recursive_run_renames_files_at_every_depth_and_is_idempotent() {
    let tree = library_tree();
    let home = TempTree::new();
    let root = tree.join("library");

    let first = run_dots(home.path(), &["--recurse"], &root);
    assert_success(&first);
    assert!(stdout(&first).contains("Renamed 4 files"), "{}", stdout(&first));

    let expected = vec![
        "library/",
        "library/.hidden dir/",
        "library/.hidden dir/secret file.mkv: secret",
        "library/Top.Level.File.txt: top",
        "library/empty dir/",
        "library/show name/",
        "library/show name/Some.Episode.One.mkv: one",
        "library/show name/season one/",
        "library/show name/season one/Already.Formatted.mkv: formatted",
        "library/show name/season one/Another.Episode.Two.mkv: two",
        "library/show name/season one/extras/",
        "library/show name/season one/extras/Behind.the.Scenes.mp4: extras",
    ];
    assert_eq!(tree.snapshot(), expected);

    let second = run_dots(home.path(), &["--recurse"], &root);
    assert_success(&second);
    assert_eq!(tree.snapshot(), expected);
}

#[test]
fn prefix_dir_recursive_leaves_input_directory_files_and_uses_subdirectory_names() {
    let tree = TempTree::new();
    tree.file_with("input/top level file.txt", "top");
    tree.file_with("input/show name/some episode.txt", "episode");
    let home = TempTree::new();
    let root = tree.join("input");

    let output = run_dots(home.path(), &["-R"], &root);
    assert_success(&output);

    let snapshot = tree.snapshot();
    assert!(
        snapshot.contains(&"input/top level file.txt: top".to_string()),
        "files directly in the input directory should be unchanged: {snapshot:?}"
    );
    assert!(
        snapshot
            .iter()
            .any(|entry| entry.starts_with("input/show name/Show.Name.")),
        "subdirectory files should use the subdirectory name as prefix: {snapshot:?}"
    );
}

#[test]
fn recursive_directory_run_renames_nested_directories_deepest_first() {
    let tree = library_tree();
    let home = TempTree::new();
    let root = tree.join("library");

    let output = run_dots(home.path(), &["--recurse", "--directory"], &root);
    assert_success(&output);

    assert_eq!(
        tree.dirs(),
        vec![
            "library",
            "library/.hidden dir",
            "library/Empty Dir",
            "library/Show Name",
            "library/Show Name/Season One",
            "library/Show Name/Season One/Extras",
        ]
    );
    assert_eq!(tree.files().len(), 6, "renaming directories should keep every file");

    let again = run_dots(home.path(), &["--recurse", "--directory"], &root);
    assert_success(&again);
    assert_eq!(tree.dirs().len(), 6);
}

#[test]
fn conflicting_targets_keep_every_file() {
    let tree = TempTree::new();
    tree.file_with("library/nested/some file.mkv", "first");
    tree.file_with("library/nested/some_file.mkv", "second");
    let home = TempTree::new();

    let output = run_dots(home.path(), &["--recurse"], &tree.join("library"));
    assert_success(&output);

    let files = tree.files();
    assert_eq!(files.len(), 2, "no file should be lost: {files:?}");
    assert!(tree.exists("library/nested/Some.File.mkv"));
}

#[test]
fn an_explicit_file_matches_any_include_glob_or_substring() {
    let tree = TempTree::new();
    tree.file_with("library/selected clip.mkv", "clip");
    let home = TempTree::new();
    let file = tree.join("library/selected clip.mkv");
    let before = tree.snapshot();

    let skipped = run_dots(home.path(), &["--include", "*.mp4", "--include", "*.avi"], &file);
    assert_success(&skipped);
    assert_eq!(tree.snapshot(), before);

    let matched = run_dots(home.path(), &["--include", "*.mp4", "--include", "*.mkv"], &file);
    assert_success(&matched);
    assert_eq!(tree.snapshot(), ["library/", "library/Selected.Clip.mkv: clip"]);
}

#[test]
fn an_explicit_file_matching_an_exclude_is_skipped() {
    let tree = TempTree::new();
    tree.file_with("library/private/selected clip.mkv", "clip");
    let home = TempTree::new();
    let before = tree.snapshot();

    let output = run_dots(
        home.path(),
        &["--include", ".mkv", "--exclude", "private"],
        &tree.join("library/private/selected clip.mkv"),
    );
    assert_success(&output);
    assert_eq!(tree.snapshot(), before);
}

#[test]
fn an_explicit_file_must_match_at_least_one_literal_edit() {
    let tree = TempTree::new();
    tree.file_with("library/selected clip.mkv", "clip");
    let home = TempTree::new();
    let file = tree.join("library/selected clip.mkv");
    let before = tree.snapshot();

    let skipped = run_dots(
        home.path(),
        &["--substitute", "other", "new", "--remove", "absent"],
        &file,
    );
    assert_success(&skipped);
    assert_eq!(tree.snapshot(), before);

    let matched = run_dots(
        home.path(),
        &["--substitute", "other", "new", "--remove", "selected"],
        &file,
    );
    assert_success(&matched);
    assert_eq!(tree.snapshot(), ["library/", "library/Clip.mkv: clip"]);
}

#[test]
fn a_missing_path_is_an_error() {
    let tree = TempTree::new();
    let home = TempTree::new();

    let output = run_dots(home.path(), &[], &tree.join("does not exist"));

    assert!(!output.status.success(), "a missing path should fail");
    assert_eq!(tree.files(), Vec::<String>::new());
}

#[test]
fn renames_move_the_entries_of_an_existing_filefind_index() {
    let tree = TempTree::new();
    let file = tree.file_with("library/some file name.txt", "contents");
    let directory = tree.dir("library/some_dir");
    let nested = tree.file_with("library/some_dir/Already.Formatted.txt", "nested");
    tree.file_with("library/not indexed.txt", "contents");
    let home = TempTree::new();
    let index = IndexFixture::create(
        &home.join("filefind.db"),
        tree.path(),
        &[tree.join("library"), file, directory, nested],
    );

    let output = run_dots(home.path(), &[], &tree.join("library"));
    assert_success(&output);
    let output = run_dots(home.path(), &["--recurse", "--directory"], &tree.join("library"));
    assert_success(&output);

    assert!(
        tree.exists("library/Some Dir/Already.Formatted.txt"),
        "{:?}",
        tree.files()
    );
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(
        index.indexed_paths(),
        vec![
            "library",
            "library/Some Dir",
            "library/Some Dir/Already.Formatted.txt",
            "library/Some.File.Name.txt",
        ],
        "unindexed files stay out of the index"
    );
}

#[test]
fn renames_without_a_filefind_index_create_no_index() {
    let tree = TempTree::new();
    tree.file_with("library/some file name.txt", "contents");
    let home = TempTree::new();

    let output = run_dots(home.path(), &[], &tree.join("library"));

    assert_success(&output);
    assert!(tree.exists("library/Some.File.Name.txt"));
    assert!(!home.exists("filefind.db"));
}

#[test]
fn remove_and_case_flags_match_normalized_separators_and_case() {
    let tree = TempTree::new();
    tree.file_with("spaced/alpha some words.txt", "a");
    tree.file_with("spaced/beta.some.words.txt", "b");
    tree.file_with("spaced/keep me.txt", "k");
    tree.file_with("dotted/alpha some words.txt", "a");
    tree.file_with("dotted/keep me.txt", "k");
    tree.file_with("cased/alpha_FOO_clip.txt", "a");
    tree.file_with("cased/beta_foo_clip.txt", "b");
    tree.file_with("cased/keep me.txt", "k");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-z", "some words"], &tree.join("spaced")));
    assert_success(&run_dots(home.path(), &["-z", "some.words"], &tree.join("dotted")));
    assert_success(&run_dots(home.path(), &["-c", "-z", "FOO"], &tree.join("cased")));

    assert!(tree.exists("spaced/Alpha.txt"));
    assert!(tree.exists("spaced/Beta.txt"));
    assert!(tree.exists("spaced/keep me.txt"));
    assert!(tree.exists("dotted/Alpha.txt"));
    assert!(tree.exists("dotted/keep me.txt"));
    assert!(tree.exists("cased/Alpha.Clip.txt"));
    assert!(tree.exists("cased/Beta.Clip.txt"));
    assert!(tree.exists("cased/keep me.txt"));
}

#[test]
fn prefix_dir_does_not_duplicate_a_partial_directory_label_in_file_names() {
    let tree = TempTree::new();
    tree.file_with("Something Second/Something.1.mp4", "one");
    tree.file_with("Something Second/Something.2.mp4", "two");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/Something.Second.1.mp4"));
    assert!(tree.exists("Something Second/Something.Second.2.mp4"));
    assert!(!tree.exists("Something Second/Something.Second.Something.1.mp4"));
}

#[test]
fn prefix_dir_matches_joined_file_label_to_spaced_directory_name() {
    let tree = TempTree::new();
    tree.file_with("Something Second/SomethingSecond.1.mp4", "one");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/Something.Second.1.mp4"));
    assert!(!tree.exists("Something Second/Something.Second.SomethingSecond.1.mp4"));
}

#[test]
fn prefix_dir_matches_spaced_file_label_to_joined_directory_name() {
    let tree = TempTree::new();
    tree.file_with("SomethingSecond/Something.Second.1.mp4", "one");
    tree.file_with("SomethingSecond/Something.Second.2.mp4", "two");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("SomethingSecond")));

    assert!(tree.exists("SomethingSecond/SomethingSecond.1.mp4"));
    assert!(tree.exists("SomethingSecond/SomethingSecond.2.mp4"));
    assert!(!tree.exists("SomethingSecond/SomethingSecond.Something.Second.1.mp4"));
}

#[test]
fn prefix_dir_collapses_a_repeated_label_in_mixed_spellings() {
    let tree = TempTree::new();
    tree.file_with("Something Second/SomethingSecond.Something.Second.1.mp4", "one");
    tree.file_with("Something Second/Something.Second.SomethingSecond.2.mp4", "two");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/Something.Second.1.mp4"));
    assert!(tree.exists("Something Second/Something.Second.2.mp4"));
}

#[test]
fn prefix_dir_ignores_case_and_separators_in_the_file_label() {
    let tree = TempTree::new();
    tree.file_with("Something Second/SOMETHING_SECOND.1.mp4", "one");
    tree.file_with("Something Second/something second 2.mp4", "two");
    tree.file_with("Something Second/somethingsecond.3.mp4", "three");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/Something.Second.1.mp4"));
    assert!(tree.exists("Something Second/Something.Second.2.mp4"));
    assert!(tree.exists("Something Second/Something.Second.3.mp4"));
}

#[test]
fn prefix_dir_keeps_unrelated_and_partial_words_after_the_label() {
    let tree = TempTree::new();
    tree.file_with("Something Second/Somethings.1.mp4", "one");
    tree.file_with("Something Second/Other.2.mp4", "two");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/Something.Second.Somethings.1.mp4"));
    assert!(tree.exists("Something Second/Something.Second.Other.2.mp4"));
}

#[test]
fn prefix_dir_recursive_matches_partial_label_in_subdirectory_files() {
    let tree = TempTree::new();
    tree.file_with("input/Something Second/Something.1.mp4", "one");
    tree.file_with("input/SomethingSecond/Something.Second.2.mp4", "two");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-R"], &tree.join("input")));

    assert!(tree.exists("input/Something Second/Something.Second.1.mp4"));
    assert!(tree.exists("input/SomethingSecond/SomethingSecond.2.mp4"));
}

#[test]
fn a_label_inside_a_longer_word_of_the_file_name_is_not_removed() {
    let tree = TempTree::new();
    for directory in ["prefix", "suffix", "Art"] {
        tree.file_with(&format!("{directory}/Modern Artists Talk.mp4"), "one");
        tree.file_with(&format!("{directory}/Artists Talk.mp4"), "two");
    }
    let home = TempTree::new();

    let dryrun = run_dots(home.path(), &["-p", "--prefix", "Art"], &tree.join("prefix"));
    assert_success(&dryrun);
    assert!(
        stdout(&dryrun).contains("Art.Modern.Artists.Talk.mp4"),
        "{}",
        stdout(&dryrun)
    );
    assert!(tree.exists("prefix/Modern Artists Talk.mp4"));

    assert_success(&run_dots(home.path(), &["--prefix", "Art"], &tree.join("prefix")));
    assert_success(&run_dots(home.path(), &["--suffix", "Art"], &tree.join("suffix")));
    assert_success(&run_dots(home.path(), &["-b"], &tree.join("Art")));

    assert!(tree.exists("prefix/Art.Modern.Artists.Talk.mp4"));
    assert!(tree.exists("prefix/Art.Artists.Talk.mp4"));
    assert!(tree.exists("suffix/Artists.Talk.Art.mp4"));
    assert!(tree.exists("suffix/Modern.Artists.Talk.Art.mp4"));
    assert!(tree.exists("Art/Art.Modern.Artists.Talk.mp4"));
    assert!(tree.exists("Art/Art.Artists.Talk.mp4"));
}

#[test]
fn suffix_dir_matches_partial_and_joined_labels_in_file_names() {
    let tree = TempTree::new();
    tree.file_with("Something Second/1.Something.mp4", "one");
    tree.file_with("Something Second/2.SomethingSecond.mp4", "two");
    tree.file_with("Something Second/3.Other.mp4", "three");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &["-j"], &tree.join("Something Second")));

    assert!(tree.exists("Something Second/1.Something.Second.mp4"));
    assert!(tree.exists("Something Second/2.Something.Second.mp4"));
    assert!(tree.exists("Something Second/3.Other.Something.Second.mp4"));
}

#[test]
fn explicit_symlink_operand_renames_the_link_and_never_traverses_directory_symlink() {
    let tree = TempTree::new();
    let referent = tree.file_with("outside/Real Clip.mp4", "real payload");
    let Some(file_link) = tree.try_symlink("outside/Real Clip.mp4", "links/Alias Name.mp4") else {
        return;
    };
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &[referent, file_link.clone()]);

    assert_success(&run_dots(home.path(), &[], &file_link));

    // Referent name and bytes must remain untouched while the link itself is renamed.
    assert_eq!(tree.read("outside/Real Clip.mp4"), "real payload");
    assert!(!tree.exists("outside/Real.Clip.mp4"));
    assert!(std::fs::symlink_metadata(&file_link).is_err());
    let renamed_link = tree.join("links/Alias.Name.mp4");
    assert!(
        std::fs::symlink_metadata(&renamed_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(tree.read("links/Alias.Name.mp4"), "real payload");

    let indexed = index.indexed_paths();
    assert!(indexed.iter().any(|path| path == "links/Alias.Name.mp4"), "{indexed:?}");
    assert!(
        indexed.iter().any(|path| path == "outside/Real Clip.mp4"),
        "{indexed:?}"
    );
    assert!(
        !indexed.iter().any(|path| path == "links/Alias Name.mp4"),
        "{indexed:?}"
    );

    // Directory symlink passed to file mode must be rejected rather than recursing into its target.
    tree.file_with("target_dir/Should Not Rename.mp4", "keep");
    let Some(dir_link) = tree.try_symlink("target_dir", "links/Dir Link") else {
        return;
    };
    let rejected = run_dots(home.path(), &["-r"], &dir_link);
    assert!(
        !rejected.status.success(),
        "dots must refuse to traverse an explicit directory symlink"
    );
    assert_eq!(tree.read("target_dir/Should Not Rename.mp4"), "keep");
    assert!(!tree.exists("target_dir/Should.Not.Rename.mp4"));
}

#[test]
fn real_rename_error_exits_nonzero_while_recording_completed_moves_and_keeping_skips_nonfatal() {
    let tree = TempTree::new();
    let good = tree.file_with("Good Clip.mp4", "good bytes");
    let blocked = tree.file_with("Some Clip.mp4", "blocked bytes");
    let blocking_dir = tree.dir("Some.Clip.mp4");
    tree.file_with("Some.Clip.mp4/keep.txt", "nested");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.db"), tree.path(), &[good, blocked, blocking_dir]);

    let output = run_dots(home.path(), &["--force"], tree.path());
    assert!(
        !output.status.success(),
        "real rename error must exit nonzero:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Completed rename succeeds and is queued, while blocked file and directory stay intact.
    assert_eq!(tree.read("Good.Clip.mp4"), "good bytes");
    assert!(!tree.exists("Good Clip.mp4"));
    assert_eq!(tree.read("Some Clip.mp4"), "blocked bytes");
    assert_eq!(tree.read("Some.Clip.mp4/keep.txt"), "nested");

    let indexed = index.indexed_paths();
    assert!(indexed.iter().any(|path| path == "Good.Clip.mp4"), "{indexed:?}");
    assert!(!indexed.iter().any(|path| path == "Good Clip.mp4"), "{indexed:?}");
    assert!(indexed.iter().any(|path| path == "Some Clip.mp4"), "{indexed:?}");

    // Existing-file skips without --force remain nonfatal.
    let skip_tree = TempTree::new();
    skip_tree.file_with("Skip Clip.mp4", "source");
    skip_tree.file_with("Skip.Clip.mp4", "existing");
    assert_success(&run_dots(home.path(), &[], skip_tree.path()));
    assert_eq!(skip_tree.read("Skip Clip.mp4"), "source");
    assert_eq!(skip_tree.read("Skip.Clip.mp4"), "existing");
}

#[test]
fn a_name_with_spaces_after_its_last_dot_has_no_extension() {
    let tree = TempTree::new();
    tree.file_with("input/Dr. Strangelove 1964", "film");
    tree.file_with("input/Dr. Who 1996.mkv", "video");
    let home = TempTree::new();

    assert_success(&run_dots(home.path(), &[], &tree.join("input")));

    assert_eq!(tree.files(), ["input/Dr.Strangelove.1964", "input/Dr.Who.1996.mkv"]);
}

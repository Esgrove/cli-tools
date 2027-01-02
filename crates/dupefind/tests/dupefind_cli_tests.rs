//! End to end tests that run the `dupefind` binary against nested directory trees.
//!
//! They cover print mode leaving the tree untouched, moving duplicates out of a nested tree without losing files,
//! repeated runs, and the exit status for paths that cannot be scanned.
//! The child process runs with an empty `CLI_TOOLS_CONFIG`, so it reads no user config.
//! The filefind index variables point at missing files unless a test creates an index,
//! so no run touches the user's index.

use std::ffi::OsString;
use std::path::Path;
use std::process::Output;

use cli_tools_common::test_support::{TempTree, isolated_command};
use filefind_common::test_support::IndexFixture;

/// Run the `dupefind` binary with the given arguments and no filefind index.
fn dupefind(arguments: &[&str]) -> Output {
    dupefind_with_environment(arguments, &[])
}

/// Run the `dupefind` binary with the given arguments and extra environment variables.
fn dupefind_with_environment(arguments: &[&str], environment: &[(&str, OsString)]) -> Output {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dupefind-cli-tests");
    isolated_command(env!("CARGO_BIN_EXE_dupefind"), &home)
        .args(arguments)
        .envs(environment.iter().map(|(key, value)| (*key, value)))
        .output()
        .expect("dupefind should run")
}

/// Standard output and error of a finished run as one lossy string.
fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Tree with the same show in three nested directories and one unrelated file.
fn tree_with_duplicates() -> TempTree {
    let tree = TempTree::new();
    tree.file_with("shows/season1/Some.Show.mp4", "one");
    tree.file_with("shows/season1/extra/Some.Show.1080p.mp4", "two");
    tree.file_with("archive/2020/old/deeper/Some.Show.mkv", "three");
    tree.file_with("shows/Other.Thing.mp4", "unique");
    tree.file_with("shows/notes.txt", "not a video");
    tree.file_with(".hidden/Some.Show.mp4", "hidden");
    tree
}

/// Contents of every file in the tree, sorted.
fn contents(tree: &TempTree) -> Vec<String> {
    let mut contents: Vec<String> = tree.files().iter().map(|relative| tree.read(relative)).collect();
    contents.sort();
    contents
}

/// Files outside the duplicates directory.
fn files_outside_duplicates(tree: &TempTree) -> Vec<String> {
    tree.files()
        .into_iter()
        .filter(|path| !path.starts_with("Duplicates/"))
        .collect()
}

#[test]
fn print_mode_reports_the_group_and_changes_nothing() {
    let tree = tree_with_duplicates();
    let before = tree.snapshot();
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind(&[&root, "--recurse", "--print"]);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Some.Show.mp4"), "{text}");
    assert!(text.contains("Some.Show.mkv"), "{text}");
    assert!(
        !text.contains("Other.Thing"),
        "a unique file is not a duplicate: {text}"
    );
    assert_eq!(tree.snapshot(), before);
}

#[test]
fn print_mode_without_recursion_finds_nothing_in_subdirectories() {
    let tree = tree_with_duplicates();
    let before = tree.snapshot();
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind(&[&root, "-p"]);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("No duplicates found"), "{text}");
    assert_eq!(tree.snapshot(), before);
}

#[test]
fn moving_keeps_the_best_copy_in_place_and_loses_nothing() {
    let tree = tree_with_duplicates();
    let before = contents(&tree);
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind(&[&root, "-r", "-m"]);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert_eq!(contents(&tree), before, "no file contents may be lost");
    assert_eq!(
        files_outside_duplicates(&tree),
        vec![
            ".hidden/Some.Show.mp4",
            "shows/Other.Thing.mp4",
            "shows/notes.txt",
            "shows/season1/extra/Some.Show.1080p.mp4",
        ],
        "only the 1080p copy and unrelated files stay: {:?}",
        tree.snapshot()
    );
}

#[test]
fn move_preview_numbers_repeated_destinations() {
    let tree = TempTree::new();
    tree.file_with("keeper/Some.Show.1080p.mp4", "keeper");
    tree.file_with("archive/Some.Show.mp4", "archive");
    tree.file_with("shows/Some.Show.mp4", "show");
    let before = tree.snapshot();
    let root = tree.path().to_string_lossy();

    let preview = dupefind(&[&root, "--recurse", "--move", "--print"]);

    let text = output_text(&preview);
    assert!(preview.status.success(), "{text}");
    let destinations: Vec<_> = text.lines().filter_map(|line| line.split_once("Move: ")).collect();
    assert_eq!(destinations.len(), 2, "{text}");
    assert!(destinations[0].1.ends_with("Some.Show.mp4"), "{text}");
    assert!(destinations[1].1.ends_with("Some.Show.1.mp4"), "{text}");
    assert_eq!(tree.snapshot(), before);

    let run = dupefind(&[&root, "--recurse", "--move"]);

    let text = output_text(&run);
    assert!(run.status.success(), "{text}");
    let moved = text.lines().filter_map(|line| line.split_once("Move: "));
    assert!(
        destinations
            .into_iter()
            .map(|(_, path)| path)
            .eq(moved.map(|(_, path)| path))
    );
    assert_eq!(files_outside_duplicates(&tree), ["keeper/Some.Show.1080p.mp4"]);
    assert_eq!(contents(&tree), ["archive", "keeper", "show"]);
}

#[test]
fn a_second_move_run_changes_nothing() {
    let tree = tree_with_duplicates();
    let root = tree.path().to_string_lossy().into_owned();

    let first = dupefind(&[&root, "-r", "-m"]);
    assert!(first.status.success(), "{}", output_text(&first));
    let after_first_run = tree.snapshot();
    let second = dupefind(&[&root, "-r", "-m"]);

    assert!(second.status.success(), "{}", output_text(&second));
    assert_eq!(tree.snapshot(), after_first_run);
}

#[test]
fn a_missing_path_fails() {
    let tree = TempTree::new();
    let missing = tree.join("missing").to_string_lossy().into_owned();

    let output = dupefind(&[&missing, "-p"]);

    assert!(!output.status.success(), "{}", output_text(&output));
}

#[test]
fn an_empty_nested_tree_finds_no_duplicates() {
    let tree = TempTree::with_entries(&["a/b/c/", "d/"]);
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind(&[&root, "-r", "-m"]);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("No duplicates found"), "{text}");
    assert_eq!(tree.dirs(), vec!["a", "a/b", "a/b/c", "d"]);
}

#[test]
fn moving_duplicates_moves_their_entries_in_an_existing_filefind_index() {
    let tree = TempTree::new();
    let keeper = tree.file_with("shows/Some.Show.1080p.mp4", "keeper");
    let copy = tree.file_with("archive/Some.Show.mp4", "copy");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), tree.path(), &[keeper, copy]);
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind_with_environment(&[&root, "--recurse", "--move"], &index.environment());

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    let moved: Vec<String> = tree
        .files()
        .into_iter()
        .filter(|path| path.starts_with("Duplicates/"))
        .collect();
    assert_eq!(moved.len(), 1, "{:?}", tree.snapshot());
    let mut expected = vec![moved[0].clone(), "shows/Some.Show.1080p.mp4".to_string()];
    expected.sort();
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(index.indexed_paths(), expected);
}

#[test]
fn the_index_mode_finds_duplicates_only_among_indexed_files() {
    let tree = TempTree::new();
    tree.file_with("shows/Some.Show.mp4", "one");
    tree.file_with("archive/deep/Some.Show.mkv", "two");
    tree.file_with("unindexed/Other.Thing.mp4", "three");
    tree.file_with("unindexed/deeper/Other.Thing.mkv", "four");
    // The binary resolves its input roots, which on macOS turns the temporary "/var" path into "/private/var",
    // so the index lists the files under the same resolved root that the binary reads.
    let resolved_root = cli_tools_common::resolve_required_input_path(tree.path()).unwrap();
    let first = resolved_root.join("shows").join("Some.Show.mp4");
    let second = resolved_root.join("archive").join("deep").join("Some.Show.mkv");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), &resolved_root, &[first, second]);
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind_with_environment(&[&root, "-I", "-r", "-p"], &index.environment());

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Some.Show"), "{text}");
    assert!(!text.contains("Other.Thing"), "{text}");
}

#[test]
fn the_index_mode_drops_files_that_were_deleted_after_indexing() {
    let tree = TempTree::new();
    let first = tree.file_with("a/Some.Show.mp4", "one");
    let second = tree.file_with("b/Some.Show.mp4", "two");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), tree.path(), &[first, second.clone()]);
    std::fs::remove_file(&second).unwrap();
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind_with_environment(&[&root, "--index", "--recurse", "--print"], &index.environment());

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("No duplicates found"), "{text}");
}

#[test]
fn the_index_mode_walks_a_root_outside_the_index() {
    let indexed = TempTree::new();
    let indexed_file = indexed.file_with("Indexed.Only.mp4", "indexed");
    let outside = TempTree::new();
    outside.file_with("a/Some.Show.mp4", "one");
    outside.file_with("b/Some.Show.mkv", "two");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), indexed.path(), &[indexed_file]);
    let root = outside.path().to_string_lossy().into_owned();

    let output = dupefind_with_environment(&[&root, "-I", "-r", "-p"], &index.environment());

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("filefind index does not cover"), "{text}");
    assert!(text.contains("Some.Show"), "{text}");
}

#[test]
fn the_index_mode_walks_a_root_that_is_not_among_the_configured_paths() {
    let tree = TempTree::new();
    let indexed_file = tree.file_with("media/Indexed.Only.mp4", "indexed");
    tree.file_with("downloads/a/Some.Show.mp4", "one");
    tree.file_with("downloads/b/Some.Show.mkv", "two");
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), tree.path(), &[indexed_file]);
    let media = format!("{:?}", tree.join("media").to_string_lossy());
    let config = home.file_with("filefind.toml", format!("[daemon]\npaths = [{media}]\n"));
    let mut environment = index.environment();
    environment[1].1 = config.into_os_string();
    let root = tree.join("downloads").to_string_lossy().into_owned();

    let output = dupefind_with_environment(&[&root, "-I", "-r", "-p"], &environment);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("filefind index does not cover"), "{text}");
    assert!(text.contains("Some.Show"), "{text}");
}

#[test]
fn the_index_mode_walks_a_directory_the_daemon_excludes() {
    let tree = TempTree::new();
    tree.file_with("library/skipped/Some.Movie.1080p.mp4", "one");
    tree.file_with("library/skipped/Some.Movie.720p.mkv", "two");
    tree.file_with("library/Duplicates/Old.Clip.1080p.mp4", "three");
    tree.file_with("library/Duplicates/Old.Clip.720p.mkv", "four");
    let resolved_root = cli_tools_common::resolve_required_input_path(&tree.join("library")).unwrap();
    let home = TempTree::new();
    let index = IndexFixture::create(&home.join("filefind.redb"), &resolved_root, &[]);
    let excluded = ["skipped", "Duplicates"]
        .map(|name| format!("{:?}", resolved_root.join(name).to_string_lossy()))
        .join(", ");
    let config = home.file_with("filefind.toml", format!("[daemon]\nexclude = [{excluded}]\n"));
    let mut environment = index.environment();
    environment[1].1 = config.into_os_string();
    let library = resolved_root.to_string_lossy().into_owned();
    let skipped = resolved_root.join("skipped").to_string_lossy().into_owned();

    for arguments in [
        [library.as_str(), "-I", "-r", "-p"].as_slice(),
        &[&skipped, "-I", "-p"],
        &[&library, &skipped, "-I", "-r", "-p"],
    ] {
        let output = dupefind_with_environment(arguments, &environment);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Some.Movie.1080p.mp4"), "{arguments:?}: {text}");
        assert!(!text.contains("Old.Clip"), "{arguments:?}: {text}");
    }

    // Without recursion only the direct files of a root are candidates.
    let output = dupefind_with_environment(&[&library, "-I", "-p"], &environment);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!text.contains("Some.Movie"), "{text}");
}

#[test]
fn the_index_mode_walks_the_roots_when_there_is_no_index() {
    let tree = tree_with_duplicates();
    let root = tree.path().to_string_lossy().into_owned();

    let output = dupefind(&[&root, "-I", "-r", "-p"]);

    let text = output_text(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("could not be read"), "{text}");
    assert!(text.contains("Some.Show"), "{text}");
}

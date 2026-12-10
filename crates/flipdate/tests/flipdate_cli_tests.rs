//! End to end tests for the `flipdate` binary.
//!
//! Each test runs the compiled binary on a nested temporary tree and checks the exit code, the output,
//! and the exact tree left on disk.
//! An empty `CLI_TOOLS_CONFIG` disables the user config,
//! so every option starts from its default and each test passes the flags it relies on.
//! The filefind index variables point inside the tree, so no run touches the user's index.

use std::process::{Command, Output};

use cli_tools_common::test_support::TempTree;
use filefind_common::Database;
use filefind_common::test_support::IndexFixture;

/// Run the binary with the given arguments and an isolated home directory.
fn run_flipdate(tree: &TempTree, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flipdate"))
        .args(args)
        .current_dir(tree.path())
        .env("HOME", tree.path())
        // Skip the user config, since Windows resolves the home directory without HOME.
        .env("CLI_TOOLS_CONFIG", "")
        .env("NO_COLOR", "1")
        .env("FILEFIND_DB", tree.join("home/filefind.db"))
        .env("FILEFIND_CONFIG", tree.join("home/filefind.toml"))
        .output()
        .expect("flipdate should start")
}

/// Standard output as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Realistic library with dated files at several depths, plus files that must stay as they are.
fn library() -> TempTree {
    let tree = TempTree::new();
    tree.file_with("media/Report 31.12.2020.txt", "report");
    tree.file_with("media/music/Song 01.05.2021.mp3", "song");
    tree.file_with("media/music/live/Clip 15.06.2022.mp4", "clip");
    tree.file_with("media/music/live/photos/Photo 2.3.2023.jpg", "photo");
    tree.file_with("media/music/live/photos/plain.txt", "plain");
    tree.file_with("media/.hidden/Secret 01.02.2020.txt", "secret");
    tree.file_with("media/music/ok 2020.01.02.txt", "ok");
    tree
}

#[test]
fn dryrun_lists_planned_renames_and_changes_nothing() {
    let tree = library();
    let before = tree.snapshot();

    let output = run_flipdate(&tree, &["media", "--recurse", "--print"]);

    assert!(output.status.success(), "{output:?}");
    let printed = stdout(&output);
    for expected in [
        "Report 2020.12.31.txt",
        "Song 2021.05.01.mp3",
        "Clip 2022.06.15.mp4",
        "Photo 2023.03.02.jpg",
    ] {
        assert!(printed.contains(expected), "missing {expected} in:\n{printed}");
    }
    assert!(
        !printed.contains("Secret"),
        "hidden files should be skipped:\n{printed}"
    );
    assert_eq!(tree.snapshot(), before);
}

#[test]
fn print_mode_omits_a_rename_blocked_by_the_canonical_file() {
    let tree = TempTree::new();
    tree.file_with("media/Report 31.12.2020.txt", "incoming report");
    tree.file_with("media/Report 2020.12.31.txt", "existing report");
    tree.file_with("media/Song 01.05.2021.mp3", "song");
    let before = tree.snapshot();

    let preview = run_flipdate(&tree, &["media", "--print"]);

    assert!(preview.status.success(), "{preview:?}");
    let printed = stdout(&preview);
    assert!(printed.contains("Song 2021.05.01.mp3"), "{printed}");
    assert!(!printed.contains("Report"), "{printed}");
    assert!(String::from_utf8_lossy(&preview.stderr).contains("File already exists"));
    assert_eq!(tree.snapshot(), before);

    let run = run_flipdate(&tree, &["media"]);

    assert!(run.status.success(), "{run:?}");
    assert_eq!(tree.read("media/Report 31.12.2020.txt"), "incoming report");
    assert_eq!(tree.read("media/Report 2020.12.31.txt"), "existing report");
    assert_eq!(tree.read("media/Song 2021.05.01.mp3"), "song");
}

#[test]
fn recursive_run_renames_every_level_and_a_second_run_changes_nothing() {
    let tree = library();

    let output = run_flipdate(&tree, &["media", "--recurse"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        tree.files(),
        vec![
            "media/.hidden/Secret 01.02.2020.txt",
            "media/Report 2020.12.31.txt",
            "media/music/Song 2021.05.01.mp3",
            "media/music/live/Clip 2022.06.15.mp4",
            "media/music/live/photos/Photo 2023.03.02.jpg",
            "media/music/live/photos/plain.txt",
            "media/music/ok 2020.01.02.txt",
        ]
    );
    assert_eq!(tree.read("media/music/live/photos/Photo 2023.03.02.jpg"), "photo");

    let after_first_run = tree.snapshot();
    let output = run_flipdate(&tree, &["media", "--recurse"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(tree.snapshot(), after_first_run);
}

#[test]
fn without_recurse_only_the_top_level_is_renamed() {
    let tree = library();

    let output = run_flipdate(&tree, &["media"]);

    assert!(output.status.success(), "{output:?}");
    assert!(tree.exists("media/Report 2020.12.31.txt"));
    assert!(tree.exists("media/music/Song 01.05.2021.mp3"));
}

#[test]
fn directory_mode_renames_nested_directories() {
    let tree = TempTree::new();
    tree.file_with("trips/Trip 24.12.2019/Day 01.02.2020/notes.txt", "notes");

    let output = run_flipdate(&tree, &["trips", "--dir", "--recurse"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(tree.read("trips/2019-12-24 Trip/2020-02-01 Day/notes.txt"), "notes");
}

#[test]
fn force_keeps_both_files_that_map_to_the_same_name() {
    let tree = TempTree::new();
    tree.file_with("files/x 01.02.2020.txt", "first");
    tree.file_with("files/x 1.2.2020.txt", "second");

    let output = run_flipdate(&tree, &["files", "--force"]);

    assert!(output.status.success(), "{output:?}");
    let mut contents: Vec<String> = tree.files().iter().map(|relative| tree.read(relative)).collect();
    contents.sort();
    assert_eq!(contents, vec!["first", "second"]);
}

/// Check that a blocked rename leaves an unrelated swap untouched.
#[test]
fn a_failed_rename_restores_staged_inputs_from_an_unrelated_swap() {
    let tree = TempTree::new();
    tree.file_with("files/A 2005.12.23.jpg", "blocked source");
    tree.file_with("files/A 2023.12.05.jpg/keep.txt", "existing directory");
    tree.file_with("files/B 2005.12.23.jpg", "first swap input");
    tree.file_with("files/B 2023.12.05.jpg", "second swap input");
    let before = tree.snapshot();

    let output = run_flipdate(&tree, &["files", "--swap", "--force"]);

    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("A 2005.12.23.jpg"), "{error}");
    assert_eq!(tree.snapshot(), before);
}

/// Verify that recovery reports the temporary path instead of replacing a completed rename.
#[test]
fn a_staged_input_keeps_its_recovery_path_when_its_name_is_occupied() {
    let tree = TempTree::new();
    tree.file_with("files/05.12.2023.jpg", "first chain input");
    tree.file_with("files/2023.12.05.jpg", "second chain input");
    tree.dir("files/2005.12.23.jpg");

    let output = run_flipdate(&tree, &["files", "--swap", "--force"]);

    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("2005.12.23.jpg"), "{error}");
    assert!(error.contains("2023.12.05.jpg.flipdate-tmp"), "{error}");
    assert_eq!(tree.read("files/2023.12.05.jpg"), "first chain input");
    assert_eq!(tree.read("files/2023.12.05.jpg.flipdate-tmp"), "second chain input");
}

#[test]
fn missing_path_is_an_error() {
    let tree = TempTree::new();

    let output = run_flipdate(&tree, &["does-not-exist"]);

    assert!(!output.status.success(), "{output:?}");
    assert_eq!(tree.snapshot(), Vec::<String>::new());
}

#[test]
fn renames_move_the_entries_of_an_existing_filefind_index() {
    let tree = TempTree::new();
    let report = tree.file_with("media/Report 31.12.2020.txt", "report");
    tree.file_with("media/Song 01.05.2021.mp3", "song");
    let index = IndexFixture::create(&tree.join("home/filefind.db"), &tree.join("media"), &[report]);

    let output = run_flipdate(&tree, &["--recurse", "media"]);

    assert!(output.status.success(), "{}", stdout(&output));
    assert!(tree.exists("media/Song 2021.05.01.mp3"));
    assert!(
        index.pending_change_count() > 0,
        "the run should queue its index changes"
    );
    assert_eq!(index.indexed_paths(), vec!["Report 2020.12.31.txt"]);
}

#[test]
fn directory_dryrun_reports_two_directories_flipping_to_the_same_name() {
    let tree = TempTree::new();
    tree.file_with("media/Trip 31.12.2020/a.jpg", "a");
    tree.file_with("media/31.12.2020 Trip/b.jpg", "b");
    let before = tree.snapshot();

    let dryrun = run_flipdate(&tree, &["media", "--dir", "--print"]);
    let real = TempTree::new();
    real.file_with("media/Trip 31.12.2020/a.jpg", "a");
    real.file_with("media/31.12.2020 Trip/b.jpg", "b");
    let real_output = run_flipdate(&real, &["media", "--dir"]);

    assert!(dryrun.status.success(), "{dryrun:?}");
    assert_eq!(tree.snapshot(), before);
    let preview = format!("{}{}", stdout(&dryrun), String::from_utf8_lossy(&dryrun.stderr));
    let result = format!(
        "{}{}",
        stdout(&real_output),
        String::from_utf8_lossy(&real_output.stderr)
    );
    assert!(result.contains("already exists"), "{result}");
    assert!(
        preview.contains("already exists"),
        "the dry run should report the collision the real run hits:\n{preview}"
    );
}

#[test]
fn directory_mode_forwards_year_and_swap_flags() {
    let year_tree = TempTree::new();
    year_tree.dir("trips/12.06.11 Trip");
    let year_output = run_flipdate(&year_tree, &["trips", "--dir", "--year"]);
    assert!(year_output.status.success(), "{year_output:?}");
    assert!(year_tree.exists("trips/2012-06-11 Trip"));

    let swap_tree = TempTree::new();
    swap_tree.dir("trips/archive_2005.12.23");
    let swap_output = run_flipdate(&swap_tree, &["trips", "--dir", "--swap"]);
    assert!(swap_output.status.success(), "{swap_output:?}");
    assert!(swap_tree.exists("trips/2023-12-05_archive"));
}

#[test]
fn swap_and_chain_preserve_both_index_rows_and_their_metadata() {
    let tree = TempTree::new();
    let swap_first = tree.file_with("media/photo 2005.12.23.jpg", "short A");
    let swap_second = tree.file_with("media/photo 2023.12.05.jpg", "much longer B payload");
    let chain_first = tree.file_with("media/05.12.2023.jpg", "chain first");
    let chain_second = tree.file_with("media/2023.12.05.jpg", "chain second longer");
    let db_path = tree.join("home/filefind.db");
    let index = IndexFixture::create(
        &db_path,
        &tree.join("media"),
        &[swap_first, swap_second, chain_first, chain_second],
    );

    let output = run_flipdate(&tree, &["media", "--swap", "--force"]);
    assert!(output.status.success(), "{output:?}");

    assert_eq!(tree.read("media/photo 2023.12.05.jpg"), "short A");
    assert_eq!(tree.read("media/photo 2005.12.23.jpg"), "much longer B payload");
    assert_eq!(tree.read("media/2023.12.05.jpg"), "chain first");
    assert_eq!(tree.read("media/2005.12.23.jpg"), "chain second longer");

    assert_eq!(
        index.indexed_paths(),
        vec![
            "2005.12.23.jpg",
            "2023.12.05.jpg",
            "photo 2005.12.23.jpg",
            "photo 2023.12.05.jpg",
        ]
    );

    let database = Database::open(&db_path).expect("open index db");
    let media_root = tree.join("media");
    let size_for = |name: &str| {
        database
            .get_file_by_path(&media_root.join(name).to_string_lossy())
            .expect("query entry")
            .unwrap_or_else(|| panic!("missing indexed row for {name}"))
            .size
    };
    assert_eq!(size_for("photo 2023.12.05.jpg"), 7);
    assert_eq!(size_for("photo 2005.12.23.jpg"), 21);
    assert_eq!(size_for("2023.12.05.jpg"), 11);
    assert_eq!(size_for("2005.12.23.jpg"), 19);
}

#[test]
fn swap_with_one_unindexed_input_never_inserts_the_unindexed_file() {
    let tree = TempTree::new();
    let indexed_source = tree.file_with("media/photo 2005.12.23.jpg", "short A");
    tree.file_with("media/photo 2023.12.05.jpg", "unindexed payload");
    let db_path = tree.join("home/filefind.db");
    let index = IndexFixture::create(&db_path, &tree.join("media"), &[indexed_source]);

    let output = run_flipdate(&tree, &["media", "--swap", "--force"]);
    assert!(output.status.success(), "{output:?}");

    assert_eq!(tree.read("media/photo 2023.12.05.jpg"), "short A");
    assert_eq!(tree.read("media/photo 2005.12.23.jpg"), "unindexed payload");
    assert_eq!(index.indexed_paths(), vec!["photo 2023.12.05.jpg"]);

    let database = Database::open(&db_path).expect("open index db");
    let media_root = tree.join("media");
    let entry = database
        .get_file_by_path(&media_root.join("photo 2023.12.05.jpg").to_string_lossy())
        .expect("query entry")
        .expect("moved indexed entry");
    assert_eq!(entry.size, 7);
}

#[test]
fn partial_chain_failure_reconciles_completed_move_and_preserved_recovery_path() {
    let tree = TempTree::new();
    let first = tree.file_with("media/05.12.2023.jpg", "first chain");
    let second = tree.file_with("media/2023.12.05.jpg", "second chain longer");
    tree.dir("media/2005.12.23.jpg");
    let db_path = tree.join("home/filefind.db");
    let index = IndexFixture::create(&db_path, &tree.join("media"), &[first, second]);

    let output = run_flipdate(&tree, &["media", "--swap", "--force"]);
    assert!(!output.status.success(), "{output:?}");

    assert_eq!(
        index.indexed_paths(),
        vec!["2023.12.05.jpg", "2023.12.05.jpg.flipdate-tmp"]
    );
    let database = Database::open(&db_path).expect("open index db");
    let media_root = tree.join("media");
    let first_entry = database
        .get_file_by_path(&media_root.join("2023.12.05.jpg").to_string_lossy())
        .expect("query first")
        .expect("first moved row");
    let recovery_entry = database
        .get_file_by_path(&media_root.join("2023.12.05.jpg.flipdate-tmp").to_string_lossy())
        .expect("query recovery")
        .expect("recovery row");
    assert_eq!(first_entry.size, 11);
    assert_eq!(recovery_entry.size, 19);
}

#[test]
fn draining_flipdate_swap_after_daemon_already_observed_it_preserves_swapped_metadata() {
    let tree = TempTree::new();
    let first = tree.file_with("media/2023.05.12.jpg", "short first");
    let second = tree.file_with("media/2023.12.05.jpg", "much longer second!");
    let db_path = tree.join("filefind.redb");
    let index = IndexFixture::create(&db_path, &tree.join("media"), &[first.clone(), second.clone()]);
    // The index stores normalized absolute paths, which differ from the mixed separator paths on Windows.
    let first_indexed = std::path::absolute(&first).unwrap();
    let second_indexed = std::path::absolute(&second).unwrap();

    let output = run_flipdate(&tree, &["media", "--swap", "--force"]);
    assert!(output.status.success(), "{output:?}");

    // Simulate the daemon observing the swap on disk before the queued batch drains.
    let database = Database::open(&db_path).expect("open index db");
    let volume_id = database.get_all_volumes().unwrap()[0].id.unwrap();
    let mut observed_first = filefind_common::FileEntry::new(
        volume_id,
        "2023.05.12.jpg".to_string(),
        first_indexed.to_string_lossy().into_owned(),
        false,
    );
    observed_first.size = 19;
    let mut observed_second = filefind_common::FileEntry::new(
        volume_id,
        "2023.12.05.jpg".to_string(),
        second_indexed.to_string_lossy().into_owned(),
        false,
    );
    observed_second.size = 11;
    database.insert_file(&observed_first).unwrap();
    database.insert_file(&observed_second).unwrap();
    drop(database);

    // Draining the pending queue must preserve the already-observed swapped sizes.
    assert_eq!(index.indexed_paths(), vec!["2023.05.12.jpg", "2023.12.05.jpg"]);
    let database = Database::open(&db_path).expect("open index db");
    assert_eq!(
        database
            .get_file_by_path(&first_indexed.to_string_lossy())
            .unwrap()
            .unwrap()
            .size,
        19
    );
    assert_eq!(
        database
            .get_file_by_path(&second_indexed.to_string_lossy())
            .unwrap()
            .unwrap()
            .size,
        11
    );
}

#[test]
fn explicit_symlink_operand_renames_the_link_and_never_traverses_directory_symlink() {
    let tree = TempTree::new();
    let referent = tree.file_with("outside/12.05.2023.jpg", "real photo");
    let Some(file_link) = tree.try_symlink("outside/12.05.2023.jpg", "links/05.12.2023.jpg") else {
        return;
    };
    let db_path = tree.join("home/filefind.db");
    let index = IndexFixture::create(&db_path, tree.path(), &[referent, file_link.clone()]);

    let output = run_flipdate(&tree, &["links/05.12.2023.jpg"]);
    assert!(output.status.success(), "{output:?}");

    assert_eq!(tree.read("outside/12.05.2023.jpg"), "real photo");
    assert!(!tree.exists("outside/2023.05.12.jpg"));
    assert!(std::fs::symlink_metadata(&file_link).is_err());
    let renamed_link = tree.join("links/2023.12.05.jpg");
    assert!(
        std::fs::symlink_metadata(&renamed_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(tree.read("links/2023.12.05.jpg"), "real photo");

    let indexed = index.indexed_paths();
    assert!(indexed.iter().any(|path| path == "links/2023.12.05.jpg"), "{indexed:?}");
    assert!(
        indexed.iter().any(|path| path == "outside/12.05.2023.jpg"),
        "{indexed:?}"
    );
    assert!(
        !indexed.iter().any(|path| path == "links/05.12.2023.jpg"),
        "{indexed:?}"
    );

    // Directory symlink must never be traversed into its target in file mode or directory mode.
    tree.file_with("target_dir/05.12.2023.jpg", "keep");
    tree.dir("target_dir/12.06.2023 Trip");
    let Some(_dir_link) = tree.try_symlink("target_dir", "links/linked_dir") else {
        return;
    };
    let file_mode_rejected = run_flipdate(&tree, &["links/linked_dir", "--recurse"]);
    assert!(!file_mode_rejected.status.success());
    assert!(tree.exists("target_dir/05.12.2023.jpg"));

    let dir_mode_rejected = run_flipdate(&tree, &["links/linked_dir", "--dir", "--recurse"]);
    assert!(!dir_mode_rejected.status.success());
    assert!(tree.exists("target_dir/12.06.2023 Trip"));
}

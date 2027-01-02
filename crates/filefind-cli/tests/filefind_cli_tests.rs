//! End to end CLI tests for the `filefind` binary.
//!
//! Each test builds an isolated `redb` index and configuration under a temporary directory,
//! setting `FILEFIND_DB`, `FILEFIND_CONFIG`, `CLI_TOOLS_CONFIG`, and `CLI_TOOLS_DB`
//! so no run touches the user's real index, config, or lock database.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cli_tools_common::PathChange;
use cli_tools_common::test_support::{TempTree, isolated_command, stdout};
use filefind_common::{Database, FileEntry, IndexedVolume, VolumeType, index_queue};

/// Test harness holding an isolated temp tree, database path, config path, and lock database path.
struct CliHarness {
    /// Temporary root directory owning every test artifact.
    tree: TempTree,
    /// Canonicalized root path used for indexed volumes and paths on disk.
    root: PathBuf,
    /// Isolated filefind index database path.
    db_path: PathBuf,
    /// Isolated filefind TOML config path.
    config_path: PathBuf,
    /// Isolated shared cli-tools lock database path.
    tools_db_path: PathBuf,
    /// Isolated daemon IPC path that nothing listens on, so a running daemon is never reached.
    ipc_path: PathBuf,
}

impl CliHarness {
    /// Create a fresh isolated test harness with a default empty config file.
    fn new() -> Self {
        let tree = TempTree::new();
        let root = canonical_root(tree.path());
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).expect("create state dir");
        let db_path = state_dir.join("filefind.redb");
        let config_path = state_dir.join("filefind.toml");
        let tools_db_path = state_dir.join("cli-tools.redb");
        let ipc_path = state_dir.join("filefindd.sock");
        fs::write(&config_path, "").expect("write empty config");
        Self {
            tree,
            root,
            db_path,
            config_path,
            tools_db_path,
            ipc_path,
        }
    }

    /// Write TOML contents to the isolated `FILEFIND_CONFIG` file.
    fn write_config(&self, contents: &str) {
        fs::write(&self.config_path, contents).expect("write config");
    }

    /// Open or create the isolated filefind database.
    fn open_database(&self) -> Database {
        Database::open(&self.db_path).expect("open test database")
    }

    /// Build a configured `filefind` command with all environment overrides isolated.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = isolated_command(env!("CARGO_BIN_EXE_filefind"), &self.root);
        command
            .args(args)
            .current_dir(&self.root)
            .env("FILEFIND_DB", &self.db_path)
            .env("FILEFIND_CONFIG", &self.config_path)
            .env("CLI_TOOLS_DB", &self.tools_db_path)
            .env("FILEFIND_IPC_PATH", &self.ipc_path)
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE");
        command
    }

    /// Run `filefind` with the given arguments and return its captured output.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .env("NO_COLOR", "1")
            .output()
            .expect("filefind should start")
    }

    /// Run `filefind` with `CLICOLOR_FORCE=1` to verify color configuration handling.
    fn run_with_forced_color(&self, args: &[&str]) -> Output {
        self.command(args)
            .env("CLICOLOR_FORCE", "1")
            .output()
            .expect("filefind should start")
    }

    /// Run `filefind` with stdin input (for interactive move confirmations).
    fn run_with_stdin(&self, args: &[&str], stdin_input: &str) -> Output {
        let mut child = self
            .command(args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("filefind should spawn");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_input.as_bytes()).expect("write stdin");
        }
        child.wait_with_output().expect("wait for filefind")
    }
}

/// Convert captured stdout bytes to owned lines.
fn stdout_lines(output: &Output) -> Vec<String> {
    stdout(output).lines().map(String::from).collect()
}

/// Format a path as a TOML basic string with escaped backslashes.
fn toml_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "\\\\")
}

/// Canonicalize the temporary root the way a user writes a configured path.
///
/// Windows adds the `\\?\` extended-length prefix, which configured volume paths never carry,
/// so it is stripped there to keep moved paths inside the indexed volume.
fn canonical_root(path: &Path) -> PathBuf {
    let canonical = path.canonicalize().expect("temp tree root should canonicalize");
    #[cfg(windows)]
    if let Some(stripped) = canonical.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        return PathBuf::from(stripped);
    }
    canonical
}

/// Build an indexed file entry for a path on the given volume.
fn indexed_file(volume_id: i64, path: &Path, size: u64) -> FileEntry {
    FileEntry {
        id: None,
        volume_id,
        parent_id: None,
        name: path
            .file_name()
            .expect("file path should have file name")
            .to_string_lossy()
            .into_owned(),
        full_path: path.to_string_lossy().into_owned(),
        is_directory: false,
        size,
        created_time: None,
        modified_time: None,
        mft_reference: None,
    }
}

#[test]
fn case_sensitive_flag_filters_plain_glob_and_all_searches() {
    let harness = CliHarness::new();
    let mut database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).unwrap();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "CASE-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();

    let upper = indexed.join("README.md");
    let lower = indexed.join("readme.txt");
    let mixed = indexed.join("Readme_Notes.TXT");
    database
        .insert_files_batch(&[
            indexed_file(volume_id, &upper, 10),
            indexed_file(volume_id, &lower, 10),
            indexed_file(volume_id, &mixed, 10),
        ])
        .unwrap();
    drop(database);

    // Case-sensitive plain search matches only exact case.
    let plain = harness.run(&["-l", "-c", "README"]);
    assert!(plain.status.success(), "{plain:?}");
    assert_eq!(stdout_lines(&plain), vec![upper.to_string_lossy().into_owned()]);

    // Case-sensitive glob search matches only exact case.
    let glob = harness.run(&["-l", "-c", "README*"]);
    assert!(glob.status.success(), "{glob:?}");
    assert_eq!(stdout_lines(&glob), vec![upper.to_string_lossy().into_owned()]);

    // Case-sensitive AND search matches only exact case.
    let all = harness.run(&["-l", "-a", "-c", "Readme", "*.TXT"]);
    assert!(all.status.success(), "{all:?}");
    assert_eq!(stdout_lines(&all), vec![mixed.to_string_lossy().into_owned()]);
}

#[test]
fn search_applies_queued_index_changes_first() {
    let harness = CliHarness::new();
    let mut database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).unwrap();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "QUEUE-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    let old_path = indexed.join("old_name.txt");
    let new_path = indexed.join("new_name.txt");
    fs::write(&new_path, "contents").unwrap();
    database
        .insert_files_batch(&[indexed_file(volume_id, &old_path, 8)])
        .unwrap();
    index_queue::enqueue(&database, &[PathChange::moved_file(&old_path, &new_path)], false).unwrap();
    drop(database);

    let output = harness.run(&["-l", "name"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout_lines(&output), vec![new_path.to_string_lossy().into_owned()]);
    let database = harness.open_database();
    assert_eq!(index_queue::pending_count(&database).unwrap(), 0);
}

/// Index files with the given relative paths and contents under one volume, writing them to disk.
fn index_written_files(harness: &CliHarness, files: &[(&str, &[u8])]) -> Vec<PathBuf> {
    let mut database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).expect("create indexed dir");
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "DUPE-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .expect("upsert volume");
    let mut paths = Vec::new();
    let mut entries = Vec::new();
    for (relative, contents) in files {
        let path = indexed.join(relative);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create parent dir");
        fs::write(&path, contents).expect("write file");
        entries.push(indexed_file(volume_id, &path, contents.len() as u64));
        paths.push(path);
    }
    database.insert_files_batch(&entries).expect("insert files");
    paths
}

#[test]
fn duplicates_match_normalized_names() {
    let harness = CliHarness::new();
    index_written_files(
        &harness,
        &[
            ("a/Movie.2160p.x265.mkv", b"one"),
            ("b/Movie.1080p.mp4", b"two!"),
            ("c/Other.mkv", b"three"),
        ],
    );

    let stem = harness.run(&["duplicates"]);
    assert!(stem.status.success(), "{stem:?}");
    assert_eq!(stdout(&stem), "");

    let normalized = harness.run(&["duplicates", "-m", "normalized"]);
    assert!(normalized.status.success(), "{normalized:?}");
    let text = stdout(&normalized);
    assert!(text.starts_with("movie (2)"), "{text}");
    assert!(!text.contains("Other.mkv"), "{text}");
}

#[test]
fn duplicates_match_size_with_a_minimum() {
    let harness = CliHarness::new();
    index_written_files(
        &harness,
        &[
            ("small_a.bin", b"ab"),
            ("small_b.bin", b"cd"),
            ("large_a.bin", b"0123456789"),
            ("large_b.dat", b"9876543210"),
        ],
    );

    let all_sizes = harness.run(&["duplicates", "-m", "size"]);
    assert!(all_sizes.status.success(), "{all_sizes:?}");
    assert_eq!(stdout(&all_sizes).matches("(2)").count(), 2);

    let large_only = harness.run(&["duplicates", "-m", "size", "-z", "5"]);
    assert!(large_only.status.success(), "{large_only:?}");
    let text = stdout(&large_only);
    assert_eq!(text.matches("(2)").count(), 1, "{text}");
    assert!(text.contains("large_a.bin") && text.contains("large_b.dat"), "{text}");
}

#[test]
fn duplicates_hash_keeps_only_identical_contents() {
    let harness = CliHarness::new();
    let paths = index_written_files(
        &harness,
        &[
            ("one/first.bin", b"same contents"),
            ("two/renamed copy.bin", b"same contents"),
            ("three/same size.bin", b"diff contents"),
        ],
    );

    let output = harness.run(&["duplicates", "-H"]);

    assert!(output.status.success(), "{output:?}");
    let text = stdout(&output);
    assert!(text.starts_with("identical, "), "{text}");
    assert!(text.contains(&*paths[0].to_string_lossy()), "{text}");
    assert!(text.contains(&*paths[1].to_string_lossy()), "{text}");
    assert!(!text.contains(&*paths[2].to_string_lossy()), "{text}");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Skipped") && !text.contains("Skipped"),
        "every file was readable: {output:?}"
    );
    assert!(
        harness.tools_db_path.exists(),
        "hashes are cached in the isolated cli-tools database"
    );
}

#[test]
fn duplicates_hash_counts_files_it_cannot_read() {
    let harness = CliHarness::new();
    let paths = index_written_files(
        &harness,
        &[
            ("one/first.bin", b"same contents"),
            ("two/copy.bin", b"same contents"),
            ("three/gone.bin", b"same contents"),
        ],
    );
    fs::remove_file(&paths[2]).expect("remove an indexed file");

    let output = harness.run(&["duplicates", "-H"]);

    assert!(output.status.success(), "{output:?}");
    let text = format!("{}{}", stdout(&output), String::from_utf8_lossy(&output.stderr));
    assert!(text.contains("Skipped 1 file that could not be read"), "{text}");
    assert!(text.contains(&*paths[0].to_string_lossy()), "{text}");
    assert!(!text.contains(&*paths[2].to_string_lossy()), "{text}");
}

#[test]
fn literal_underscore_search_does_not_act_as_wildcard() {
    let harness = CliHarness::new();
    let mut database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).unwrap();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "LIKE-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();

    let underscore = indexed.join("a_b.txt");
    let wildcard_trap = indexed.join("axb.txt");
    database
        .insert_files_batch(&[
            indexed_file(volume_id, &underscore, 10),
            indexed_file(volume_id, &wildcard_trap, 10),
        ])
        .unwrap();
    drop(database);

    let output = harness.run(&["-l", "a_b"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout_lines(&output), vec![underscore.to_string_lossy().into_owned()]);
}

#[test]
fn max_results_config_caps_results_and_zero_is_unlimited() {
    let harness = CliHarness::new();
    let mut database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).unwrap();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "LIMIT-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();

    let files: Vec<FileEntry> = (1..=5)
        .map(|index| indexed_file(volume_id, &indexed.join(format!("item_{index}.txt")), 10))
        .collect();
    database.insert_files_batch(&files).unwrap();
    drop(database);

    harness.write_config("[cli]\nmax_results = 2\n");
    let capped = harness.run(&["-l", "item_"]);
    assert!(capped.status.success(), "{capped:?}");
    let capped_lines = stdout_lines(&capped);
    assert_eq!(
        capped_lines.len(),
        2,
        "expected 2 capped results, got: {capped_lines:?}"
    );

    harness.write_config("[cli]\nmax_results = 0\n");
    let unlimited = harness.run(&["-l", "item_"]);
    assert!(unlimited.status.success(), "{unlimited:?}");
    let unlimited_lines = stdout_lines(&unlimited);
    assert_eq!(unlimited_lines.len(), 5, "expected all 5 results when max_results = 0");
}

#[test]
fn color_false_config_disables_ansi_escapes() {
    let harness = CliHarness::new();
    let database = harness.open_database();
    let indexed = harness.root.join("indexed");
    fs::create_dir_all(&indexed).unwrap();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "COLOR-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    database
        .insert_file(&indexed_file(volume_id, &indexed.join("report.txt"), 10))
        .unwrap();
    drop(database);

    harness.write_config("[cli]\ncolor = true\n");
    let colored_output = harness.run_with_forced_color(&["-l", "report"]);
    assert!(colored_output.status.success(), "{colored_output:?}");
    assert!(
        stdout(&colored_output).contains("\x1b["),
        "expected ANSI color codes when color = true"
    );

    harness.write_config("[cli]\ncolor = false\n");
    let plain_output = harness.run_with_forced_color(&["-l", "report"]);
    assert!(plain_output.status.success(), "{plain_output:?}");
    let plain = stdout(&plain_output);
    assert!(
        !plain.contains("\x1b["),
        "expected no ANSI color codes when color = false, got: {plain:?}"
    );
    assert!(plain.contains("report.txt"));
}

#[test]
fn move_uses_live_file_size_when_file_grew_since_indexing() {
    let harness = CliHarness::new();
    let indexed = harness.root.join("indexed");
    let source_dir = indexed.join("source");
    let dest_dir = indexed.join("dest");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&dest_dir).unwrap();

    let source_file = source_dir.join("growing.bin");
    let live_contents = vec![b'x'; 64];
    fs::write(&source_file, &live_contents).unwrap();

    let database = harness.open_database();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "GROW-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    // Store a stale smaller size (5 bytes) in the index while disk has 64 bytes.
    database.insert_file(&indexed_file(volume_id, &source_file, 5)).unwrap();
    drop(database);

    harness.write_config(&format!("[daemon]\npaths = [\"{}\"]\n", toml_path(&indexed)));

    let dest_str = dest_dir.to_string_lossy().into_owned();
    let output = harness.run_with_stdin(&["-l", "--move", &dest_str, "growing.bin"], "y\n");
    assert!(output.status.success(), "{output:?}");

    let moved_path = dest_dir.join("growing.bin");
    assert!(!source_file.exists());
    assert_eq!(fs::read(&moved_path).unwrap(), live_contents);
    let printed = stdout(&output);
    assert!(
        printed.contains("64 B"),
        "expected live 64 B size in move output, got:\n{printed}"
    );

    let database = harness.open_database();
    assert!(
        database
            .get_file_by_path(&source_file.to_string_lossy())
            .unwrap()
            .is_none()
    );
    assert!(
        database
            .get_file_by_path(&moved_path.to_string_lossy())
            .unwrap()
            .is_some()
    );
}

#[test]
fn move_refuses_indexed_file_replaced_by_live_directory() {
    let harness = CliHarness::new();
    let indexed = harness.root.join("indexed");
    let source_dir = indexed.join("source");
    let dest_dir = indexed.join("dest");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&dest_dir).unwrap();

    // Seed the index as if `report.bin` were a file, while on disk it is a populated directory.
    let live_dir = source_dir.join("report.bin");
    fs::create_dir_all(&live_dir).unwrap();
    fs::write(live_dir.join("child.txt"), "do not move").unwrap();

    // Also place an existing destination file and pass --force to verify destination backup/overwrite never runs.
    let existing_dest = dest_dir.join("report.bin");
    fs::write(&existing_dest, "existing destination").unwrap();

    let database = harness.open_database();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "DIR-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    database.insert_file(&indexed_file(volume_id, &live_dir, 128)).unwrap();
    drop(database);

    harness.write_config(&format!("[daemon]\npaths = [\"{}\"]\n", toml_path(&indexed)));

    let dest_str = dest_dir.to_string_lossy().into_owned();
    let output = harness.run_with_stdin(&["-l", "--force", "--move", &dest_str, "report.bin"], "y\n");
    assert!(output.status.success(), "{output:?}");

    assert!(live_dir.is_dir(), "live directory must remain in place");
    assert_eq!(fs::read_to_string(live_dir.join("child.txt")).unwrap(), "do not move");
    assert_eq!(fs::read_to_string(&existing_dest).unwrap(), "existing destination");

    let database = harness.open_database();
    assert!(
        database
            .get_file_by_path(&live_dir.to_string_lossy())
            .unwrap()
            .is_some(),
        "stale source row must remain unchanged after refused move"
    );
    assert!(
        database
            .get_file_by_path(&existing_dest.to_string_lossy())
            .unwrap()
            .is_none(),
        "destination row must not be created after refused move"
    );
}

#[test]
fn move_out_of_configured_scope_removes_source_from_index() {
    let harness = CliHarness::new();
    let indexed = harness.root.join("indexed");
    let outside = harness.root.join("outside");
    fs::create_dir_all(&indexed).unwrap();
    fs::create_dir_all(&outside).unwrap();

    let source_file = indexed.join("export.txt");
    fs::write(&source_file, "exported payload").unwrap();

    let database = harness.open_database();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "SCOPE-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    database
        .insert_file(&indexed_file(volume_id, &source_file, 16))
        .unwrap();
    drop(database);

    harness.write_config(&format!("[daemon]\npaths = [\"{}\"]\n", toml_path(&indexed)));

    let outside_str = outside.to_string_lossy().into_owned();
    let output = harness.run_with_stdin(&["-l", "--move", &outside_str, "export.txt"], "y\n");
    assert!(output.status.success(), "{output:?}");

    let moved_path = outside.join("export.txt");
    assert!(!source_file.exists(), "source should have moved out of indexed root");
    assert_eq!(fs::read_to_string(&moved_path).unwrap(), "exported payload");

    let database = harness.open_database();
    assert!(
        database
            .get_file_by_path(&source_file.to_string_lossy())
            .unwrap()
            .is_none(),
        "source entry should be removed from index when moved outside configured paths"
    );
    assert!(
        database
            .get_file_by_path(&moved_path.to_string_lossy())
            .unwrap()
            .is_none(),
        "out-of-scope destination must not be inserted into index"
    );
    let _ = &harness.tree;
}

#[test]
fn move_into_excluded_directory_removes_source_from_index() {
    let harness = CliHarness::new();
    let indexed = harness.root.join("indexed");
    let excluded_dir = indexed.join("ignored");
    fs::create_dir_all(&excluded_dir).unwrap();

    let source_file = indexed.join("temp_note.txt");
    fs::write(&source_file, "secret note").unwrap();

    let database = harness.open_database();
    let volume_id = database
        .upsert_volume(&IndexedVolume::new(
            "EXCL-VOL".into(),
            indexed.to_string_lossy().into_owned(),
            VolumeType::Local,
        ))
        .unwrap();
    database
        .insert_file(&indexed_file(volume_id, &source_file, 11))
        .unwrap();
    drop(database);

    harness.write_config(&format!(
        "[daemon]\npaths = [\"{}\"]\nexclude = [\"ignored\"]\n",
        toml_path(&indexed)
    ));

    let excluded_str = excluded_dir.to_string_lossy().into_owned();
    let output = harness.run_with_stdin(&["-l", "--move", &excluded_str, "temp_note.txt"], "y\n");
    assert!(output.status.success(), "{output:?}");

    let moved_path = excluded_dir.join("temp_note.txt");
    assert!(!source_file.exists());
    assert_eq!(fs::read_to_string(&moved_path).unwrap(), "secret note");

    let database = harness.open_database();
    assert!(
        database
            .get_file_by_path(&source_file.to_string_lossy())
            .unwrap()
            .is_none(),
        "source entry should be removed from index when moved into an excluded directory"
    );
    assert!(
        database
            .get_file_by_path(&moved_path.to_string_lossy())
            .unwrap()
            .is_none(),
        "excluded destination must not be stored in index"
    );
}

#[test]
fn web_subcommand_help_lists_expected_flags() {
    let harness = CliHarness::new();
    let output = harness.run(&["web", "-h"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("-H, --host"));
    assert!(stdout.contains("-p, --port"));
    assert!(stdout.contains("-n, --no-open"));
    assert!(stdout.contains("-R, --read-only"));
}

#[test]
fn offline_search_without_an_index_reports_it_missing_without_creating_one() {
    let harness = CliHarness::new();

    let output = harness.run(&["anything"]);
    assert!(
        !output.status.success(),
        "offline filefind search without an index should fail"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("Database not found"),
        "expected a missing database message, got: {combined}"
    );
    assert!(
        !harness.db_path.exists(),
        "read-only offline search must not create filefind.redb"
    );
}

#[test]
fn web_subcommand_enforces_identity_read_only_policy_and_ephemeral_port() {
    let temp_a = tempfile::tempdir().unwrap();
    let temp_b = tempfile::tempdir().unwrap();
    let db_a = temp_a.path().join("filefind.redb");
    let db_b = temp_b.path().join("filefind.redb");
    let cfg_a = temp_a.path().join("filefind.toml");
    let cfg_b = temp_b.path().join("filefind.toml");
    std::fs::write(&cfg_a, "").unwrap();
    std::fs::write(&cfg_b, "").unwrap();

    // Seed both databases so offline opens succeed cleanly.
    let _ = filefind_common::Database::open(&db_a).unwrap();
    let _ = filefind_common::Database::open(&db_b).unwrap();
    let db_id_a = filefind_common::database_identity(&db_a);

    // Mock a running write-enabled filefind-web server serving db_a.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop_mock = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_mock);
    let escaped_db_id = db_id_a.replace('\\', "\\\\").replace('"', "\\\"");
    let body = format!(
        "{{\"service\":\"filefind-web\",\"status\":\"ok\",\"source\":\"offline_database\",\
         \"generation\":1,\"allow_mutations\":true,\"database_id\":\"{escaped_db_id}\"}}"
    );
    let mock_thread = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut discard = [0u8; 512];
                let _ = stream.read(&mut discard);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    });

    // 1. Compatible reuse (matching DB + allow_mutations=true) succeeds and exits 0.
    let ok_reuse = isolated_command(env!("CARGO_BIN_EXE_filefind"), temp_a.path())
        .args(["web", "--no-open", "--host", "127.0.0.1", "--port", &port.to_string()])
        .env("FILEFIND_IPC_PATH", "")
        .output()
        .unwrap();
    assert!(
        ok_reuse.status.success(),
        "compatible reuse failed: {}",
        String::from_utf8_lossy(&ok_reuse.stderr)
    );

    // 2. --read-only must REFUSE to attach to a write-enabled server.
    let read_only_refused = isolated_command(env!("CARGO_BIN_EXE_filefind"), temp_a.path())
        .args([
            "web",
            "--no-open",
            "--read-only",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .env("FILEFIND_IPC_PATH", "")
        .output()
        .unwrap();
    assert!(
        !read_only_refused.status.success(),
        "read-only request must never attach to write-enabled server"
    );

    // 3. Different database path must REFUSE to attach.
    let diff_db_refused = isolated_command(env!("CARGO_BIN_EXE_filefind"), temp_b.path())
        .args(["web", "--no-open", "--host", "127.0.0.1", "--port", &port.to_string()])
        .env("FILEFIND_IPC_PATH", "")
        .output()
        .unwrap();
    assert!(
        !diff_db_refused.status.success(),
        "different database must never attach to another index's server"
    );

    stop_mock.store(true, Ordering::Relaxed);
    mock_thread.join().unwrap();
}

#[test]
fn web_subcommand_refuses_unrelated_listener() {
    let temp_a = tempfile::tempdir().unwrap();
    let db_a = temp_a.path().join("filefind.redb");
    let cfg_a = temp_a.path().join("filefind.toml");
    std::fs::write(&cfg_a, "").unwrap();
    let _ = filefind_common::Database::open(&db_a).unwrap();

    // Unrelated listener returning {"status":"ok"} must be REFUSED.
    let unrelated = TcpListener::bind("127.0.0.1:0").unwrap();
    let unrelated_port = unrelated.local_addr().unwrap().port();
    let unrelated_thread = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = unrelated.accept() {
            let mut discard = [0u8; 512];
            let _ = stream.read(&mut discard);
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let unrelated_refused = isolated_command(env!("CARGO_BIN_EXE_filefind"), temp_a.path())
        .args([
            "web",
            "--no-open",
            "--host",
            "127.0.0.1",
            "--port",
            &unrelated_port.to_string(),
        ])
        .env("FILEFIND_IPC_PATH", "")
        .output()
        .unwrap();
    unrelated_thread.join().unwrap();
    assert!(
        !unrelated_refused.status.success(),
        "unrelated listener must not be reused as filefind-web"
    );
}

#[test]
fn web_subcommand_binds_ephemeral_port_when_port_zero_requested() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("filefind.redb");
    let cfg = temp.path().join("filefind.toml");
    std::fs::write(&cfg, "").unwrap();
    let _ = filefind_common::Database::open(&db).unwrap();

    let mut child = isolated_command(env!("CARGO_BIN_EXE_filefind"), temp.path())
        .args(["web", "--no-open", "--read-only", "--host", "127.0.0.1", "--port", "0"])
        .env("FILEFIND_IPC_PATH", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();

    let (_, after_prefix) = first_line
        .split_once("http://127.0.0.1:")
        .unwrap_or_else(|| panic!("expected listening URL in stdout, got: {first_line:?}"));
    let port_text: String = after_prefix.chars().take_while(char::is_ascii_digit).collect();
    let port: u16 = port_text.parse().expect("parse ephemeral port");
    assert_ne!(port, 0);

    let probe = filefind_web::probe_existing_server("127.0.0.1", port);
    let _ = child.kill();
    let _ = child.wait();

    let filefind_web::ServerProbe::FilefindWeb(health) = probe else {
        panic!("expected FilefindWeb on ephemeral port {port}, got {probe:?}");
    };
    assert!(!health.allow_mutations);
    assert_eq!(
        health.database_id.as_deref(),
        Some(filefind_common::database_identity(&db).as_str())
    );
}

#[test]
fn malformed_config_stops_the_run_with_the_file_and_the_problem() {
    let harness = CliHarness::new();
    harness.write_config("[daemon\npaths = 1");

    let output = harness.run(&["stats"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Failed to parse config file"), "{stderr}");
    assert!(
        stderr.contains(harness.config_path.to_string_lossy().as_ref()),
        "{stderr}"
    );
}

#[test]
fn move_plan_says_when_the_files_leave_the_index() {
    let harness = CliHarness::new();
    let indexed = harness.root.join("indexed");
    let other = indexed.join("other");
    let outside = harness.root.join("outside");
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let database = harness.open_database();
    let volume = IndexedVolume::new("PLAN".into(), indexed.to_string_lossy().into_owned(), VolumeType::Local);
    let volume_id = database.upsert_volume(&volume).unwrap();
    for name in ["kept.txt", "export.txt"] {
        let source = indexed.join(name);
        fs::write(&source, name).unwrap();
        database.insert_file(&indexed_file(volume_id, &source, 8)).unwrap();
    }
    drop(database);

    for (directory, name, leaves_index) in [(&other, "kept.txt", false), (&outside, "export.txt", true)] {
        let output = harness.run_with_stdin(&["-l", "--move", &directory.to_string_lossy(), name], "y\n");

        assert!(output.status.success(), "{output:?}");
        assert!(directory.join(name).is_file());
        let printed = stdout(&output);
        assert_eq!(printed.contains("leave the index"), leaves_index, "{printed}");
        let stored = harness
            .open_database()
            .get_file_by_path(&directory.join(name).to_string_lossy())
            .unwrap();
        assert_eq!(stored.is_some(), !leaves_index);
    }
}

#[test]
fn destination_is_created_only_when_a_move_is_confirmed() {
    let harness = CliHarness::new();
    let source = harness.root.join("note.txt");
    fs::write(&source, "note").unwrap();
    let database = harness.open_database();
    let volume = IndexedVolume::new(
        "CREATE".into(),
        harness.root.to_string_lossy().into_owned(),
        VolumeType::Local,
    );
    let volume_id = database.upsert_volume(&volume).unwrap();
    database.insert_file(&indexed_file(volume_id, &source, 4)).unwrap();
    drop(database);
    let destination = harness.root.join("new").join("nested");
    let argument = destination.to_string_lossy().into_owned();
    let move_note = |answer: &str| {
        let output = harness.run_with_stdin(&["-l", "--move", &argument, "note.txt"], answer);
        assert!(output.status.success(), "{output:?}");
    };

    move_note("n\n");
    assert!(!harness.root.join("new").exists());
    assert!(source.is_file());

    move_note("y\n");
    assert_eq!(fs::read_to_string(destination.join("note.txt")).unwrap(), "note");
    let stored = harness
        .open_database()
        .get_file_by_path(&destination.join("note.txt").to_string_lossy())
        .unwrap();
    assert!(stored.is_some());
}

#[test]
fn destination_is_not_created_when_no_file_moves() {
    let harness = CliHarness::new();
    let database = harness.open_database();
    let volume = IndexedVolume::new(
        "NOTHING".into(),
        harness.root.to_string_lossy().into_owned(),
        VolumeType::Local,
    );
    database.upsert_volume(&volume).unwrap();
    drop(database);
    let destination = harness.root.join("new");

    let output = harness.run_with_stdin(&["-l", "--move", &destination.to_string_lossy(), "note.txt"], "y\n");

    assert!(output.status.success(), "{output:?}");
    assert!(!destination.exists());
}

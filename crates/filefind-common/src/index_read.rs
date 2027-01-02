//! Reading the indexed files below chosen roots, for tools that take their candidate files from the index.
//!
//! A directory walk is slow on a network share, while the index already lists every file of its volumes.
//! [`read_default_index_files`] reads the user's index the way the filefind CLI does:
//! it never creates the database, applies the queued path changes first,
//! and reports the roots the index cannot answer for, so the caller can walk those itself.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::UserConfig;
use crate::database::Database;
use crate::index_queue::drain_with_config;
use crate::scope::{IndexScope, find_volume_id_for_path, is_path_within_root, path_to_utf8};
use crate::types::FileEntry;

/// The indexed files below the requested roots, and the roots the index does not cover.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexedFiles {
    /// Files below the covered roots, without directories, each listed once even when roots overlap.
    pub files: Vec<FileEntry>,
    /// Directories the index does not list, which the caller has to walk itself.
    ///
    /// Requested roots, as given, that are not inside any indexed volume, whose volume is offline,
    /// or that the daemon excludes, and the excluded directories below the covered roots.
    pub uncovered_roots: Vec<PathBuf>,
    /// Errors of applying the queued path changes, which leave the read itself intact.
    pub warnings: Vec<String>,
}

/// Read the files below `roots` from the user's filefind index.
///
/// Loads the filefind config, which `FILEFIND_CONFIG` and `FILEFIND_DB` can redirect,
/// and reads the index it names with [`read_index_files_with_config`].
/// When the config file cannot be read, every root is uncovered and the problem is a warning.
///
/// # Errors
/// Returns an error if the index database does not exist, cannot be opened or read,
/// a root is not valid UTF-8, or the config file cannot be read and there are no roots to walk instead.
pub fn read_default_index_files(roots: &[PathBuf]) -> Result<IndexedFiles> {
    match UserConfig::load_strict() {
        Ok(config) => read_index_files_with_config(&config, roots),
        Err(error) if roots.is_empty() => Err(error),
        Err(error) => Ok(IndexedFiles {
            files: Vec::new(),
            uncovered_roots: roots.to_vec(),
            warnings: vec![format!("{error:#}")],
        }),
    }
}

/// Read the files below `roots` from the index database that `config` names.
///
/// Never creates the database.
/// Applies the queued path changes first, the same way the filefind CLI does before it reads the index.
/// Relative roots are resolved against the current directory.
/// A root is uncovered when it is not inside any indexed volume, when its volume is offline,
/// or when the exclude rules of the daemon leave it out.
/// An existing directory below a covered root that an `exclude` rule names by its absolute path is uncovered too.
/// Files that other rules leave out, such as `exclude_patterns`, are missing without a notice,
/// since only a directory walk can find them.
/// With no roots, returns every file of every online volume.
///
/// # Errors
/// Returns an error if the index database does not exist, cannot be opened or read,
/// or a root is not valid UTF-8.
pub fn read_index_files_with_config(config: &UserConfig, roots: &[PathBuf]) -> Result<IndexedFiles> {
    let database_path = config.database_path();
    if !database_path.is_file() {
        bail!("The filefind index does not exist: {}", database_path.display());
    }
    let warnings = drain_with_config(config);
    let database = Database::open(&database_path)
        .with_context(|| format!("Failed to open the filefind index: {}", database_path.display()))?;
    let volumes = database.get_all_volumes()?;
    let online_volume_ids: HashSet<i64> = volumes
        .iter()
        .filter(|volume| volume.is_online)
        .filter_map(|volume| volume.id)
        .collect();

    if roots.is_empty() {
        let files = database
            .get_all_files()?
            .into_iter()
            .filter(|entry| !entry.is_directory && online_volume_ids.contains(&entry.volume_id))
            .collect();
        return Ok(IndexedFiles {
            files,
            uncovered_roots: Vec::new(),
            warnings,
        });
    }

    let mut indexed = IndexedFiles {
        warnings,
        ..IndexedFiles::default()
    };
    let scope = IndexScope::from_daemon_config(&config.daemon);
    let mut excluded_directories: Vec<String> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    for root in roots {
        let absolute_root = std::path::absolute(root)
            .with_context(|| format!("Failed to resolve the absolute path of {}", root.display()))?;
        let root_string = path_to_utf8(&absolute_root)?;
        let is_covered = find_volume_id_for_path(root_string, &volumes)
            .and_then(|volume_id| volumes.iter().find(|volume| volume.id == Some(volume_id)))
            .is_some_and(|volume| volume.is_online && scope.is_included(root_string, Some(&volume.mount_point)));
        if !is_covered {
            indexed.uncovered_roots.push(root.clone());
            continue;
        }
        let excluded_below: Vec<&str> = scope
            .excluded_paths_below(root_string)
            .into_iter()
            .filter(|path| Path::new(path).is_dir())
            .collect();
        for path in &excluded_below {
            if !excluded_directories
                .iter()
                .any(|listed| is_path_within_root(path, listed))
            {
                excluded_directories.push((*path).to_string());
            }
        }
        for entry in database.files_under_path(root_string)? {
            // The index can still hold files of a directory that was excluded after they were indexed.
            // The caller finds them in its walk, and must not get them twice.
            if excluded_below
                .iter()
                .any(|path| is_path_within_root(&entry.full_path, path))
            {
                continue;
            }
            if online_volume_ids.contains(&entry.volume_id) && seen_paths.insert(entry.full_path.clone()) {
                indexed.files.push(entry);
            }
        }
    }
    for excluded in excluded_directories {
        let is_listed = indexed
            .uncovered_roots
            .iter()
            .any(|root| root.to_str().is_some_and(|root| is_path_within_root(&excluded, root)));
        if !is_listed {
            indexed.uncovered_roots.push(PathBuf::from(excluded));
        }
    }
    Ok(indexed)
}

#[cfg(test)]
mod test_read_index_files_with_config {
    use cli_tools_common::PathChange;
    use tempfile::TempDir;

    use super::*;
    use crate::types::{IndexedVolume, VolumeType};

    /// A temporary index database with two volumes, each a directory of the temporary directory.
    struct TestIndex {
        temp: TempDir,
        database_path: PathBuf,
        online_volume_id: i64,
        offline_volume_id: i64,
    }

    impl TestIndex {
        /// Create the database with an online volume at `online` and an offline volume at `offline`.
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let database_path = temp.path().join("filefind.redb");
            let database = Database::open(&database_path).unwrap();
            let online_volume_id = database
                .upsert_volume(&IndexedVolume::new(
                    "ONLINE".into(),
                    path_string(&temp.path().join("online")),
                    VolumeType::Local,
                ))
                .unwrap();
            let offline_volume_id = database
                .upsert_volume(&IndexedVolume::new(
                    "OFFLINE".into(),
                    path_string(&temp.path().join("offline")),
                    VolumeType::Local,
                ))
                .unwrap();
            database.set_volume_online(offline_volume_id, false).unwrap();
            Self {
                temp,
                database_path,
                online_volume_id,
                offline_volume_id,
            }
        }

        /// The path of `relative` below the temporary directory.
        fn path(&self, relative: &str) -> PathBuf {
            relative
                .split('/')
                .fold(self.temp.path().to_path_buf(), |path, part| path.join(part))
        }

        /// Index `relative` paths on the volume `volume_id`, with directories ending in a slash.
        fn insert(&self, volume_id: i64, relative_paths: &[&str]) {
            let database = Database::open(&self.database_path).unwrap();
            for relative in relative_paths {
                let is_directory = relative.ends_with('/');
                let path = self.path(relative.trim_end_matches('/'));
                let name = path.file_name().unwrap().to_string_lossy().to_string();
                database
                    .insert_file(&FileEntry::new(volume_id, name, path_string(&path), is_directory))
                    .unwrap();
            }
        }

        /// A config that points at this database.
        fn config(&self) -> UserConfig {
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(self.database_path.clone());
            config
        }

        /// The files read below `roots`, relative to the temporary directory with forward slashes, sorted.
        fn read_relative(&self, roots: &[PathBuf]) -> (Vec<String>, IndexedFiles) {
            let indexed = read_index_files_with_config(&self.config(), roots).unwrap();
            let mut relative: Vec<String> = indexed
                .files
                .iter()
                .map(|entry| {
                    Path::new(&entry.full_path)
                        .strip_prefix(self.temp.path())
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect();
            relative.sort();
            (relative, indexed)
        }
    }

    /// The UTF-8 string of a test path.
    fn path_string(path: &Path) -> String {
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn reads_the_files_of_nested_trees_below_each_root() {
        let index = TestIndex::new();
        index.insert(
            index.online_volume_id,
            &[
                "online/a/",
                "online/a/one.txt",
                "online/a/nested/",
                "online/a/nested/two.txt",
                "online/a/nested/deeper/three.txt",
                "online/ab/sibling.txt",
                "online/b/four.txt",
            ],
        );

        let (files, indexed) = index.read_relative(&[index.path("online/a"), index.path("online/b")]);

        assert_eq!(
            files,
            vec![
                "online/a/nested/deeper/three.txt",
                "online/a/nested/two.txt",
                "online/a/one.txt",
                "online/b/four.txt",
            ]
        );
        assert_eq!(indexed.uncovered_roots, Vec::<PathBuf>::new());
        assert_eq!(indexed.warnings, Vec::<String>::new());
    }

    #[test]
    fn overlapping_roots_list_each_file_once() {
        let index = TestIndex::new();
        index.insert(index.online_volume_id, &["online/a/one.txt", "online/a/nested/two.txt"]);

        let (files, _) = index.read_relative(&[index.path("online"), index.path("online/a/nested")]);

        assert_eq!(files, vec!["online/a/nested/two.txt", "online/a/one.txt"]);
    }

    #[test]
    fn a_covered_root_without_entries_returns_no_files() {
        let index = TestIndex::new();
        index.insert(index.online_volume_id, &["online/a/one.txt"]);

        let (files, indexed) = index.read_relative(&[index.path("online/empty")]);

        assert_eq!(files, Vec::<String>::new());
        assert_eq!(indexed.uncovered_roots, Vec::<PathBuf>::new());
    }

    #[test]
    fn roots_of_offline_volumes_and_outside_the_index_are_uncovered() {
        let index = TestIndex::new();
        index.insert(index.online_volume_id, &["online/one.txt"]);
        index.insert(index.offline_volume_id, &["offline/two.txt"]);
        let offline_root = index.path("offline");
        let outside_root = index.path("elsewhere");

        let (files, indexed) = index.read_relative(&[offline_root.clone(), index.path("online"), outside_root.clone()]);

        assert_eq!(files, vec!["online/one.txt"]);
        assert_eq!(indexed.uncovered_roots, vec![offline_root, outside_root]);
    }

    #[test]
    fn excluded_directories_are_uncovered() {
        let index = TestIndex::new();
        index.insert(
            index.online_volume_id,
            &["online/one.txt", "online/media/two.txt", "online/skipped/stale.txt"],
        );
        std::fs::create_dir_all(index.path("online/skipped/nested")).unwrap();
        let mut config = index.config();
        config.daemon.exclude = [
            "online/skipped",
            "online/skipped/nested",
            "online/missing",
            "elsewhere/skipped",
        ]
        .map(|relative| path_string(&index.path(relative)))
        .to_vec();
        let read = |roots: &[PathBuf]| {
            let indexed = read_index_files_with_config(&config, roots).unwrap();
            let mut names: Vec<String> = indexed.files.into_iter().map(|entry| entry.name).collect();
            names.sort();
            (names, indexed.uncovered_roots)
        };
        let excluded = index.path("online/skipped");
        let nested = index.path("online/skipped/nested");

        // A root at or inside an excluded directory.
        assert_eq!(read(std::slice::from_ref(&excluded)), (vec![], vec![excluded.clone()]));
        assert_eq!(read(std::slice::from_ref(&nested)), (vec![], vec![nested]));
        // A root above it is read from the index, and only the excluded directory that exists is left to the caller.
        let names = vec!["one.txt".to_string(), "two.txt".to_string()];
        assert_eq!(read(&[index.path("online")]), (names.clone(), vec![excluded.clone()]));
        assert_eq!(
            read(&[index.path("online"), index.path("online/media"), excluded.clone()]),
            (names, vec![excluded])
        );
        // A root beside it is covered in full.
        assert_eq!(
            read(&[index.path("online/media")]),
            (vec!["two.txt".to_string()], vec![])
        );
    }

    #[test]
    fn only_roots_inside_the_configured_paths_are_covered() {
        let index = TestIndex::new();
        index.insert(
            index.online_volume_id,
            &["online/media/one.txt", "online/media/shows/two.txt"],
        );
        let mut config = index.config();
        config.daemon.paths = vec![path_string(&index.path("online/media"))];
        let read = |roots: &[PathBuf]| {
            let indexed = read_index_files_with_config(&config, roots).unwrap();
            let mut names: Vec<String> = indexed.files.into_iter().map(|entry| entry.name).collect();
            names.sort();
            (names, indexed.uncovered_roots)
        };
        let beside = index.path("online/downloads");
        let above = index.path("online");
        let media = index.path("online/media");
        let shows = index.path("online/media/shows");

        assert_eq!(read(std::slice::from_ref(&beside)), (vec![], vec![beside.clone()]));
        assert_eq!(read(std::slice::from_ref(&above)), (vec![], vec![above.clone()]));
        assert_eq!(read(std::slice::from_ref(&shows)), (vec!["two.txt".into()], vec![]));
        assert_eq!(
            read(&[beside.clone(), media.clone()]),
            (vec!["one.txt".into(), "two.txt".into()], vec![beside])
        );
        assert_eq!(
            read(&[media, above.clone()]),
            (vec!["one.txt".into(), "two.txt".into()], vec![above])
        );
    }

    #[test]
    fn a_hidden_root_is_uncovered() {
        let index = TestIndex::new();
        let hidden = index.path("online/.stash");

        let (files, indexed) = index.read_relative(std::slice::from_ref(&hidden));

        assert_eq!(files, Vec::<String>::new());
        assert_eq!(indexed.uncovered_roots, vec![hidden]);
    }

    #[test]
    fn no_roots_reads_every_file_of_the_online_volumes() {
        let index = TestIndex::new();
        index.insert(
            index.online_volume_id,
            &["online/dir/", "online/dir/one.txt", "online/two.txt"],
        );
        index.insert(index.offline_volume_id, &["offline/three.txt"]);

        let (files, indexed) = index.read_relative(&[]);

        assert_eq!(files, vec!["online/dir/one.txt", "online/two.txt"]);
        assert_eq!(indexed.uncovered_roots, Vec::<PathBuf>::new());
    }

    #[test]
    fn applies_the_queued_path_changes_before_reading() {
        let index = TestIndex::new();
        index.insert(index.online_volume_id, &["online/old.txt"]);
        let database = Database::open(&index.database_path).unwrap();
        crate::index_queue::enqueue(
            &database,
            &[PathChange::moved_file(
                index.path("online/old.txt"),
                index.path("online/new.txt"),
            )],
            false,
        )
        .unwrap();
        drop(database);

        let (files, indexed) = index.read_relative(&[index.path("online")]);

        assert_eq!(files, vec!["online/new.txt"]);
        assert_eq!(indexed.warnings, Vec::<String>::new());
        let database = Database::open(&index.database_path).unwrap();
        assert_eq!(crate::index_queue::pending_count(&database).unwrap(), 0);
    }

    #[test]
    fn a_queued_change_that_fails_is_returned_as_a_warning() {
        let index = TestIndex::new();
        index.insert(index.online_volume_id, &["online/kept.txt"]);
        let database = Database::open(&index.database_path).unwrap();
        crate::index_queue::enqueue(
            &database,
            &[PathChange::Removed {
                path: index.path("online/kept.txt"),
                is_directory: false,
            }],
            true,
        )
        .unwrap();
        drop(database);

        let (files, indexed) = index.read_relative(&[index.path("online")]);

        assert_eq!(files, vec!["online/kept.txt"]);
        assert_eq!(indexed.warnings.len(), 1, "{:?}", indexed.warnings);
    }

    #[test]
    fn a_missing_database_is_an_error_and_is_not_created() {
        let temp = TempDir::new().unwrap();
        let database_path = temp.path().join("missing.redb");
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(database_path.clone());

        let error = read_index_files_with_config(&config, &[]).unwrap_err();

        assert!(format!("{error:#}").contains("does not exist"));
        assert!(!database_path.exists());
    }
}

#[cfg(test)]
mod test_read_default_index_files {
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;
    use crate::config::{CONFIG_PATH_ENV, DATABASE_PATH_ENV};
    use crate::types::{IndexedVolume, VolumeType};

    /// Environment variable that tells the child test it runs inside a parent test.
    const CHILD_MARKER_ENV: &str = "FILEFIND_INDEX_READ_TEST_CHILD";

    /// Full name of the child test, which reads the index that the environment names.
    const CHILD_TEST_NAME: &str = "index_read::test_read_default_index_files::child_reads_the_environment_index";

    /// Run the child test in a new process of this test binary with `FILEFIND_DB` set to `database_path`
    /// and `FILEFIND_CONFIG` set to a missing file, and return its standard output.
    ///
    /// The environment of this process cannot change without unsafe code,
    /// and the config path is read once per process.
    fn run_child(temp: &TempDir, database_path: &Path) -> String {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                CHILD_TEST_NAME,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_MARKER_ENV, "1")
            .env(DATABASE_PATH_ENV, database_path)
            .env(CONFIG_PATH_ENV, temp.path().join("missing-filefind.toml"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            output.status.success(),
            "child test failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed"), "child test did not run:\n{stdout}");
        stdout
    }

    #[test]
    fn a_missing_environment_database_is_an_error_and_is_not_created() {
        let temp = TempDir::new().unwrap();
        let database_path = temp.path().join("missing.redb");

        let stdout = run_child(&temp, &database_path);

        assert!(
            stdout.contains("index read error: The filefind index does not exist"),
            "{stdout}"
        );
        assert!(!database_path.exists());
    }

    #[test]
    fn reads_the_database_the_environment_names() {
        let temp = TempDir::new().unwrap();
        let database_path = temp.path().join("filefind.redb");
        let root = temp.path().join("root");
        let database = Database::open(&database_path).unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "TEST".into(),
                root.to_str().unwrap().to_string(),
                VolumeType::Local,
            ))
            .unwrap();
        for name in ["one.txt", "two.txt"] {
            database
                .insert_file(&FileEntry::new(
                    volume_id,
                    name.into(),
                    root.join(name).to_str().unwrap().to_string(),
                    false,
                ))
                .unwrap();
        }
        drop(database);

        let stdout = run_child(&temp, &database_path);

        assert!(stdout.contains("indexed files: 2"), "{stdout}");
    }

    #[test]
    #[ignore = "runs only as the child process of the other tests in this module"]
    fn child_reads_the_environment_index() {
        if std::env::var_os(CHILD_MARKER_ENV).is_none() {
            return;
        }
        match read_default_index_files(&[]) {
            Ok(indexed) => println!("indexed files: {}", indexed.files.len()),
            Err(error) => println!("index read error: {error:#}"),
        }
    }
}

#[cfg(test)]
mod test_unreadable_user_config {
    use std::fs;
    use std::process::Command;

    use cli_tools_common::PathChange;
    use tempfile::TempDir;

    use super::*;
    use crate::config::{CONFIG_PATH_ENV, DATABASE_PATH_ENV};
    use crate::index_queue::{enqueue_default, enqueue_default_simultaneous_file_moves, pending_count};

    /// Environment variable that names the config file the child test runs with.
    const CHILD_MARKER_ENV: &str = "FILEFIND_BROKEN_CONFIG_TEST_CHILD";

    /// Full name of the child test, which uses the config and the index that the environment names.
    const CHILD_TEST_NAME: &str = "index_read::test_unreadable_user_config::child_uses_the_environment_config";

    /// Run the child test with `config` as the contents of the config file, or without one.
    fn run_child(config: Option<&str>) {
        let temp = TempDir::new().unwrap();
        let config_path = temp.path().join("filefind.toml");
        if let Some(config) = config {
            fs::write(&config_path, config).unwrap();
        }
        let database_path = temp.path().join("filefind.redb");
        drop(Database::open(&database_path).unwrap());

        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_TEST_NAME, "--ignored", "--test-threads=1"])
            .env(CHILD_MARKER_ENV, "1")
            .env(DATABASE_PATH_ENV, &database_path)
            .env(CONFIG_PATH_ENV, &config_path)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "the child test did not run: {stdout}");
        let queued = pending_count(&Database::open(&database_path).unwrap()).unwrap();
        assert_eq!(queued, if config.is_some() { 0 } else { 2 });
    }

    #[test]
    fn a_broken_config_is_a_warning_and_touches_no_index() {
        run_child(Some("[daemon\npaths = 1"));
    }

    #[test]
    fn a_missing_config_gives_the_defaults_without_a_warning() {
        run_child(None);
    }

    #[test]
    #[ignore = "runs only as the child process of the other tests in this module"]
    fn child_uses_the_environment_config() {
        if std::env::var_os(CHILD_MARKER_ENV).is_none() {
            return;
        }
        let config_path = PathBuf::from(std::env::var_os(CONFIG_PATH_ENV).unwrap());
        let root = config_path.parent().unwrap().to_path_buf();
        let changes = [PathChange::moved_file(root.join("old.txt"), root.join("new.txt"))];
        let warnings = [
            enqueue_default(&changes),
            enqueue_default_simultaneous_file_moves(&changes),
        ];

        if config_path.exists() {
            let indexed = read_default_index_files(std::slice::from_ref(&root)).unwrap();
            assert_eq!(indexed.files, Vec::new());
            assert_eq!(indexed.uncovered_roots, [root]);
            for warnings in warnings.iter().chain([&indexed.warnings]) {
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                assert!(warnings[0].contains("filefind.toml"), "{warnings:?}");
                assert!(warnings[0].contains("Failed to parse"), "{warnings:?}");
            }
            assert!(read_default_index_files(&[]).is_err());
        } else {
            assert_eq!(warnings, [Vec::<String>::new(), Vec::new()]);
        }
    }
}

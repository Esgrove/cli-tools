//! Query backend dispatching `filefind` reads to `filefindd` over IPC with direct `filefind.redb` fallback.
//!
//! When the daemon is running, search, duplicate detection, volume listing,
//! and statistics are answered directly from the daemon's compact in-memory index.
//! When the daemon is offline or bypassed by isolated test configuration,
//! [`QueryBackend`] drains any queued external path changes and opens `filefind.redb` directly.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Result, bail};
use cli_tools_common::{print_error, print_yellow};
use filefind_common::config::UserConfig;
use filefind_common::types::FileEntry;
use filefind_common::{
    CONFIG_PATH_ENV, DATABASE_PATH_ENV, DaemonCommand, DaemonResponse, Database, DatabaseStats, DuplicateOptions,
    DuplicatesQuery, IPC_QUERY_TIMEOUT, IndexedVolume, IpcClient, SearchMode, SearchQuery, VolumeStats, index_queue,
    resolve_unc_to_mapped_path,
};

use crate::config::CliConfig;

/// Environment variable overriding the IPC socket or named pipe path.
pub const IPC_PATH_ENV: &str = "FILEFIND_IPC_PATH";

/// Dispatches read queries to the live `filefindd` daemon over IPC,
/// falling back transparently to direct `filefind.redb` reads when the daemon is unavailable.
pub struct QueryBackend<'a> {
    /// Optional IPC client pointed at `filefindd`.
    /// `None` forces direct database reads.
    ipc_client: Option<IpcClient>,
    /// User configuration used to drain queued index updates on direct fallback.
    user_config: UserConfig,
    /// Path to `filefind.redb` for direct fallback and `--move` updates.
    database_path: PathBuf,
    /// Borrowed database handle used by unit tests with in-memory databases.
    borrowed_database: Option<&'a Database>,
    /// Lazily opened direct `filefind.redb` handle.
    database: OnceCell<Database>,
    /// Mapped drives by the prefix of their share, applied to duplicates before the drive filter.
    path_mappings: HashMap<String, String>,
}

impl QueryBackend<'static> {
    /// Create a query backend configured from `user_config` and `cli_config`.
    ///
    /// Uses IPC first during normal execution or whenever `FILEFIND_IPC_PATH` is explicitly set.
    /// Skips IPC when `FILEFIND_DB` or `FILEFIND_CONFIG` isolates the run without an explicit IPC endpoint,
    /// and an empty `FILEFIND_IPC_PATH` names none.
    #[must_use]
    pub fn from_config(user_config: UserConfig, cli_config: &CliConfig) -> Self {
        let ipc_client =
            uses_daemon(|variable| std::env::var_os(variable)).then(|| IpcClient::with_timeout(IPC_QUERY_TIMEOUT));

        Self {
            ipc_client,
            user_config,
            database_path: cli_config.database_path.clone(),
            borrowed_database: None,
            database: OnceCell::new(),
            path_mappings: cli_config.path_mappings.clone(),
        }
    }

    /// Create a query backend pointed at an explicit IPC endpoint with a fallback `database_path`.
    #[cfg(test)]
    #[must_use]
    pub fn with_ipc_client(client: IpcClient, database_path: PathBuf) -> Self {
        Self {
            ipc_client: Some(client),
            user_config: UserConfig::default(),
            database_path,
            borrowed_database: None,
            database: OnceCell::new(),
            path_mappings: HashMap::new(),
        }
    }
}

#[cfg(test)]
impl<'a> QueryBackend<'a> {
    /// Create a query backend backed directly by a borrowed [`Database`] without IPC.
    #[must_use]
    pub fn from_database_ref(database: &'a Database) -> Self {
        Self {
            ipc_client: None,
            user_config: UserConfig::default(),
            database_path: PathBuf::new(),
            borrowed_database: Some(database),
            database: OnceCell::new(),
            path_mappings: HashMap::new(),
        }
    }
}

impl QueryBackend<'_> {
    /// Return aggregate index statistics from the daemon or directly from `filefind.redb`.
    ///
    /// # Errors
    /// Returns an error if the daemon rejects the request or the fallback database cannot be opened or read.
    pub fn get_stats(&self) -> Result<DatabaseStats> {
        if let Some(ref client) = self.ipc_client {
            match client.send_command(DaemonCommand::GetIndexStats) {
                Ok(DaemonResponse::IndexStats(stats)) => return Ok(stats),
                Ok(DaemonResponse::Error(message)) => bail!("Daemon error: {message}"),
                Ok(_) | Err(_) => {}
            }
        }
        self.open_direct_database()?.get_stats()
    }

    /// Return all indexed volumes and their per-volume statistics.
    ///
    /// # Errors
    /// Returns an error if the daemon rejects the request or the fallback database cannot be opened or read.
    pub fn get_volumes_with_stats(&self) -> Result<(Vec<IndexedVolume>, HashMap<i64, VolumeStats>)> {
        if let Some(ref client) = self.ipc_client
            && let Ok(volumes_response) = client.send_command(DaemonCommand::GetVolumes)
        {
            match volumes_response {
                DaemonResponse::Volumes(volumes) => {
                    if let Ok(stats_response) = client.send_command(DaemonCommand::GetVolumeStats { volume_id: None }) {
                        match stats_response {
                            DaemonResponse::VolumeStats(entries) => {
                                let stats_map = entries
                                    .into_iter()
                                    .map(|entry| (entry.volume_id, entry.stats))
                                    .collect();
                                return Ok((volumes, stats_map));
                            }
                            DaemonResponse::Error(message) => bail!("Daemon error: {message}"),
                            _ => {}
                        }
                    }
                }
                DaemonResponse::Error(message) => bail!("Daemon error: {message}"),
                _ => {}
            }
        }

        let database = self.open_direct_database()?;
        let volumes = database.get_all_volumes()?;
        let mut stats_map = HashMap::with_capacity(volumes.len());
        for volume in &volumes {
            if let Some(volume_id) = volume.id {
                stats_map.insert(volume_id, database.get_volume_stats(volume_id)?);
            }
        }
        Ok((volumes, stats_map))
    }

    /// Find duplicate files grouped by case-insensitive file stem, filtered to `drives` when non-empty.
    ///
    /// The files of a mapped share have the path on their mapped drive, in the filter and in the result.
    ///
    /// On IPC hit, the daemon evaluates duplicates in RAM without invoking `on_progress`.
    /// On direct fallback, `on_progress` receives progress updates while scanning `filefind.redb`.
    ///
    /// # Errors
    /// Returns an error if the daemon rejects the request or the fallback database cannot be opened or read.
    pub fn find_duplicates<F>(
        &self,
        drives: &[String],
        options: &DuplicateOptions,
        on_progress: F,
    ) -> Result<Vec<(String, Vec<FileEntry>)>>
    where
        F: FnMut(u64, u64),
    {
        if let Some(ref client) = self.ipc_client {
            let query = DuplicatesQuery {
                drives: drives.to_vec(),
                limit: None,
                options: *options,
                path_mappings: self.path_mappings.clone(),
            };
            match client.send_command(DaemonCommand::FindDuplicates(query)) {
                Ok(DaemonResponse::DuplicateGroups(groups)) => {
                    return Ok(groups
                        .into_iter()
                        .map(|group| (group.stem, self.with_mapped_paths(group.files)))
                        .collect());
                }
                Ok(DaemonResponse::Error(message)) => bail!("Daemon duplicates error: {message}"),
                Ok(_) | Err(_) => {}
            }
        }

        let all_groups = self
            .open_direct_database()?
            .find_duplicates_with_options(options, on_progress)?;
        Ok(all_groups
            .into_iter()
            .filter_map(|(stem, files)| {
                let filtered: Vec<FileEntry> = self
                    .with_mapped_paths(files)
                    .into_iter()
                    .filter(|entry| entry_matches_drives(&entry.full_path, drives))
                    .collect();
                (filtered.len() >= 2).then_some((stem, filtered))
            })
            .collect())
    }

    /// Execute the configured search against the daemon's in-memory index or directly against `filefind.redb`.
    ///
    /// # Errors
    /// Returns an error if a regex pattern is invalid or the fallback database cannot be opened or read.
    pub fn search(&self, config: &CliConfig) -> Result<Vec<FileEntry>> {
        if config.patterns.is_empty() {
            return Ok(Vec::new());
        }

        if let Some(ref client) = self.ipc_client {
            let query = SearchQuery {
                patterns: config.patterns.clone(),
                mode: if config.regex {
                    SearchMode::Regex
                } else {
                    SearchMode::Auto
                },
                case_sensitive: config.case_sensitive,
                match_all: config.match_all,
                limit: usize::MAX,
            };
            match client.send_command(DaemonCommand::Search(query)) {
                Ok(DaemonResponse::SearchResults(entries)) => return Ok(entries),
                Ok(DaemonResponse::Error(message)) => bail!("{message}"),
                Ok(_) | Err(_) => {}
            }
        }

        let database = self.open_direct_database()?;
        if config.match_all {
            search_all_patterns(config, database)
        } else {
            search_any_pattern(config, database)
        }
    }

    /// Open or return the cached direct [`Database`] handle for `--move` reconciliation.
    ///
    /// # Errors
    /// Returns an error if the database file does not exist or cannot be opened.
    pub fn database_for_move(&self) -> Result<&Database> {
        self.open_direct_database()
    }

    /// Replace the path of every file on a mapped share with its path on the mapped drive.
    fn with_mapped_paths(&self, mut files: Vec<FileEntry>) -> Vec<FileEntry> {
        if !self.path_mappings.is_empty() {
            for file in &mut files {
                if let Some(mapped) = resolve_unc_to_mapped_path(&file.full_path, &self.path_mappings) {
                    file.full_path = mapped;
                }
            }
        }
        files
    }

    /// Lazily drain pending queued index changes and open `filefind.redb` on first direct access.
    fn open_direct_database(&self) -> Result<&Database> {
        if let Some(database) = self.borrowed_database {
            return Ok(database);
        }

        if let Some(database) = self.database.get() {
            return Ok(database);
        }

        if !self.database_path.exists() {
            print_error!("Database not found at: {}", self.database_path.display());
            bail!("Run the filefind daemon first to build the index");
        }

        for warning in index_queue::drain_with_config(&self.user_config) {
            print_yellow!("Could not apply a queued filefind index change: {warning}");
        }

        let database = Database::open(&self.database_path)?;
        Ok(self.database.get_or_init(|| database))
    }
}

/// Return whether this run asks the daemon, given a lookup of the environment variables.
///
/// A run that names its own database or config reaches only a daemon that it names as well,
/// since the default one holds the index of the user.
pub fn uses_daemon(variable: impl Fn(&str) -> Option<OsString>) -> bool {
    variable(IPC_PATH_ENV).is_some_and(|path| !path.is_empty())
        || (variable(DATABASE_PATH_ENV).is_none() && variable(CONFIG_PATH_ENV).is_none())
}

/// Check whether a path matches any of the requested drive filters.
pub fn entry_matches_drives(full_path: &str, drives: &[String]) -> bool {
    if drives.is_empty() {
        return true;
    }

    let entry_drive = full_path.chars().next().map(|character| character.to_ascii_uppercase());
    entry_drive.is_some_and(|drive_char| {
        drives.iter().any(|drive| {
            drive
                .chars()
                .next()
                .is_some_and(|character| character.to_ascii_uppercase() == drive_char)
        })
    })
}

/// Search `database` for results matching ANY pattern (OR mode).
///
/// # Errors
/// Returns an error if a regex pattern is invalid or a database query fails.
pub fn search_any_pattern(config: &CliConfig, database: &Database) -> Result<Vec<FileEntry>> {
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut results = Vec::new();

    for pattern in &config.patterns {
        let pattern_results = if config.regex {
            database.search_by_regex(pattern, config.case_sensitive, usize::MAX)?
        } else if pattern.contains('*') || pattern.contains('?') {
            database.search_by_glob_with_case(pattern, config.case_sensitive, usize::MAX)?
        } else {
            database.search_by_name_with_case(pattern, config.case_sensitive, usize::MAX)?
        };

        for entry in pattern_results {
            let is_new = match entry.id {
                Some(id) => seen_ids.insert(id),
                None => seen_paths.insert(entry.full_path.clone()),
            };
            if is_new {
                results.push(entry);
            }
        }
    }

    Ok(results)
}

/// Search `database` for results matching ALL patterns (AND mode).
///
/// # Errors
/// Returns an error if a regex pattern is invalid or a database query fails.
pub fn search_all_patterns(config: &CliConfig, database: &Database) -> Result<Vec<FileEntry>> {
    if config.patterns.is_empty() {
        return Ok(Vec::new());
    }

    let all_glob = config
        .patterns
        .iter()
        .all(|pattern| pattern.contains('*') || pattern.contains('?'));
    let any_glob = config
        .patterns
        .iter()
        .any(|pattern| pattern.contains('*') || pattern.contains('?'));

    if config.regex {
        database.search_by_regexes_all(&config.patterns, config.case_sensitive, usize::MAX)
    } else if all_glob {
        database.search_by_globs_all_with_case(&config.patterns, config.case_sensitive, usize::MAX)
    } else if !any_glob {
        database.search_by_names_all_with_case(&config.patterns, config.case_sensitive, usize::MAX)
    } else {
        search_all_patterns_mixed(config, database)
    }
}

/// Search `database` for results matching ALL patterns when patterns mix globs and plain substrings.
///
/// # Errors
/// Returns an error if the initial database query or subsequent glob compilation fails.
pub fn search_all_patterns_mixed(config: &CliConfig, database: &Database) -> Result<Vec<FileEntry>> {
    let Some(first_pattern) = config.patterns.first() else {
        return Ok(Vec::new());
    };
    let mut results: Vec<FileEntry> = if first_pattern.contains('*') || first_pattern.contains('?') {
        database.search_by_glob_with_case(first_pattern, config.case_sensitive, usize::MAX)?
    } else {
        database.search_by_name_with_case(first_pattern, config.case_sensitive, usize::MAX)?
    };

    for pattern in config.patterns.iter().skip(1) {
        let pattern_results: HashSet<String> = if pattern.contains('*') || pattern.contains('?') {
            database.search_by_glob_with_case(pattern, config.case_sensitive, usize::MAX)?
        } else {
            database.search_by_name_with_case(pattern, config.case_sensitive, usize::MAX)?
        }
        .into_iter()
        .map(|entry| entry.full_path)
        .collect();

        results.retain(|entry| pattern_results.contains(&entry.full_path));

        if results.is_empty() {
            break;
        }
    }

    Ok(results)
}

#[cfg(test)]
mod test_query_backend_fallback {
    use filefind_common::types::{IndexedVolume, VolumeType};
    use tempfile::tempdir;

    use super::*;
    use crate::test_utils::make_file;

    #[test]
    fn falls_back_to_direct_redb_when_ipc_endpoint_is_unreachable() {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("filefind.redb");
        let database = Database::open(&db_path).unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("FALLBACK".into(), "C:".into(), VolumeType::Local))
            .unwrap();
        database
            .insert_file(&FileEntry {
                volume_id,
                ..make_file("report.pdf", r"C:\docs\report.pdf", 420)
            })
            .unwrap();
        database
            .insert_file(&FileEntry {
                volume_id,
                ..make_file("report.txt", r"C:\docs\report.txt", 100)
            })
            .unwrap();
        drop(database);

        let missing_endpoint = temp.path().join("no-daemon.sock");
        let client = IpcClient::new().with_pipe_path(missing_endpoint);
        let backend = QueryBackend::with_ipc_client(client, db_path);

        let stats = backend.get_stats().unwrap();
        assert_eq!(stats.total_files, 2);
        assert_eq!(stats.total_size, 520);

        let (volumes, volume_stats) = backend.get_volumes_with_stats().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volume_stats.get(&volume_id).unwrap().file_count, 2);

        let duplicates = backend
            .find_duplicates(&[], &DuplicateOptions::default(), |_, _| {})
            .unwrap();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].0, "report");
    }
}

#[cfg(all(test, unix))]
mod test_query_backend_ipc {
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use filefind_common::config::OutputFormat;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use filefind_common::{DaemonCommand, DaemonResponse, IndexScope, MemoryIndex, VolumeStatsEntry};
    use tempfile::tempdir;

    use super::*;
    use crate::SortBy;
    use crate::hyperlink::Hyperlinker;
    use crate::test_utils::make_file;

    fn test_search_config(patterns: Vec<&str>) -> CliConfig {
        CliConfig {
            command: None,
            patterns: patterns.into_iter().map(String::from).collect(),
            match_all: false,
            regex: false,
            case_sensitive: false,
            drives: Vec::new(),
            files_only: false,
            directories_only: false,
            files_per_dir: 20,
            max_results: 0,
            color: false,
            output_format: OutputFormat::Grouped,
            sort_by: SortBy::Name,
            verbose: false,
            database_path: PathBuf::new(),
            path_mappings: HashMap::new(),
            index_scope: IndexScope::default(),
            move_to: None,
            force_overwrite: false,
            hyperlinks: Hyperlinker::disabled(),
        }
    }

    #[test]
    fn dispatches_queries_over_ipc_without_opening_database() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("query-backend.sock");

        let mut memory_index = MemoryIndex::new();
        let volume = IndexedVolume {
            id: Some(7),
            ..IndexedVolume::new("IPC-VOL".into(), "C:".into(), VolumeType::Ntfs)
        };
        memory_index.set_volumes(vec![volume]);
        memory_index.upsert_files(&[
            FileEntry {
                volume_id: 7,
                ..make_file("invoice.pdf", r"C:\docs\invoice.pdf", 300)
            },
            FileEntry {
                volume_id: 7,
                ..make_file("invoice.txt", r"C:\docs\invoice.txt", 120)
            },
            FileEntry {
                volume_id: 7,
                ..make_file("notes.md", r"C:\docs\notes.md", 80)
            },
        ]);

        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let server_running = Arc::clone(&running);

        let handle = thread::spawn(move || {
            while server_running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let command = DaemonCommand::read_from(&mut stream).unwrap();
                        let response = match command {
                            DaemonCommand::GetIndexStats => DaemonResponse::IndexStats(memory_index.get_stats()),
                            DaemonCommand::GetVolumes => DaemonResponse::Volumes(memory_index.get_all_volumes()),
                            DaemonCommand::GetVolumeStats { volume_id: None } => DaemonResponse::VolumeStats(
                                memory_index
                                    .get_all_volume_stats()
                                    .into_iter()
                                    .map(|(volume_id, stats)| VolumeStatsEntry { volume_id, stats })
                                    .collect(),
                            ),
                            DaemonCommand::FindDuplicates(query) => {
                                DaemonResponse::DuplicateGroups(memory_index.execute_duplicates(&query))
                            }
                            DaemonCommand::Search(query) => match memory_index.execute_search(&query) {
                                Ok(results) => DaemonResponse::SearchResults(results),
                                Err(error) => DaemonResponse::Error(error.to_string()),
                            },
                            _ => DaemonResponse::Error("Unexpected command".to_string()),
                        };
                        response.write_to(&mut stream).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = IpcClient::with_timeout(Duration::from_secs(2)).with_pipe_path(socket_path);
        // Intentionally point at a nonexistent redb file to prove IPC answered every query.
        let backend = QueryBackend::with_ipc_client(client, temp.path().join("does-not-exist.redb"));

        let stats = backend.get_stats().unwrap();
        assert_eq!(stats.volume_count, 1);
        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.total_size, 500);

        let (volumes, volume_stats) = backend.get_volumes_with_stats().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volume_stats.get(&7).unwrap().file_count, 3);

        let duplicates = backend
            .find_duplicates(&[], &DuplicateOptions::default(), |_, _| {})
            .unwrap();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].0, "invoice");
        assert_eq!(duplicates[0].1.len(), 2);

        let results = backend.search(&test_search_config(vec!["invoice"])).unwrap();
        assert_eq!(results.len(), 2);

        running.store(false, Ordering::Relaxed);
        handle.join().unwrap();
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_query_backend_named_pipe {
    use std::time::Duration;

    use filefind_common::config::OutputFormat;
    use filefind_common::test_support::PipeDaemon;
    use filefind_common::types::{FileEntry, IndexedVolume, VolumeType};
    use filefind_common::{DaemonCommand, DaemonResponse, IndexScope, MemoryIndex, VolumeStatsEntry};
    use tempfile::tempdir;

    use super::*;
    use crate::SortBy;
    use crate::hyperlink::Hyperlinker;
    use crate::test_utils::make_file;

    fn search_config(patterns: &[&str]) -> CliConfig {
        CliConfig {
            command: None,
            patterns: patterns.iter().map(ToString::to_string).collect(),
            match_all: false,
            regex: false,
            case_sensitive: false,
            drives: Vec::new(),
            files_only: false,
            directories_only: false,
            files_per_dir: 20,
            max_results: 0,
            color: false,
            output_format: OutputFormat::Grouped,
            sort_by: SortBy::Name,
            verbose: false,
            database_path: PathBuf::new(),
            path_mappings: HashMap::new(),
            index_scope: IndexScope::default(),
            move_to: None,
            force_overwrite: false,
            hyperlinks: Hyperlinker::disabled(),
        }
    }

    /// An in-memory index with one volume and three files, two of which share a stem.
    fn seeded_memory_index() -> MemoryIndex {
        let mut memory_index = MemoryIndex::new();
        let volume = IndexedVolume {
            id: Some(7),
            ..IndexedVolume::new("IPC-VOL".into(), "C:".into(), VolumeType::Ntfs)
        };
        memory_index.set_volumes(vec![volume]);
        memory_index.upsert_files(&[
            FileEntry {
                volume_id: 7,
                ..make_file("invoice.pdf", r"C:\docs\invoice.pdf", 300)
            },
            FileEntry {
                volume_id: 7,
                ..make_file("invoice.txt", r"C:\docs\invoice.txt", 120)
            },
            FileEntry {
                volume_id: 7,
                ..make_file("notes.md", r"C:\docs\notes.md", 80)
            },
        ]);
        memory_index
    }

    #[test]
    fn dispatches_queries_over_the_named_pipe_without_opening_the_database() {
        let temp = tempdir().unwrap();
        let memory_index = seeded_memory_index();
        let daemon = PipeDaemon::start(move |command| match command {
            DaemonCommand::GetIndexStats => DaemonResponse::IndexStats(memory_index.get_stats()),
            DaemonCommand::GetVolumes => DaemonResponse::Volumes(memory_index.get_all_volumes()),
            DaemonCommand::GetVolumeStats { volume_id: None } => DaemonResponse::VolumeStats(
                memory_index
                    .get_all_volume_stats()
                    .into_iter()
                    .map(|(volume_id, stats)| VolumeStatsEntry { volume_id, stats })
                    .collect(),
            ),
            DaemonCommand::FindDuplicates(query) => {
                DaemonResponse::DuplicateGroups(memory_index.execute_duplicates(&query))
            }
            DaemonCommand::Search(query) => match memory_index.execute_search(&query) {
                Ok(results) => DaemonResponse::SearchResults(results),
                Err(error) => DaemonResponse::Error(error.to_string()),
            },
            _ => DaemonResponse::Error("Unexpected command".to_string()),
        });

        let client = IpcClient::with_timeout(Duration::from_secs(2)).with_pipe_path(daemon.pipe_path().to_path_buf());
        // The database file does not exist, so every answer below came over the pipe.
        let backend = QueryBackend::with_ipc_client(client, temp.path().join("does-not-exist.redb"));

        let stats = backend.get_stats().unwrap();
        assert_eq!(stats.volume_count, 1);
        assert_eq!(stats.total_files, 3);
        assert_eq!(stats.total_size, 500);

        let (volumes, volume_stats) = backend.get_volumes_with_stats().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volume_stats.get(&7).unwrap().file_count, 3);

        let duplicates = backend
            .find_duplicates(&[], &DuplicateOptions::default(), |_, _| {})
            .unwrap();
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].0, "invoice");
        assert_eq!(duplicates[0].1.len(), 2);

        let results = backend.search(&search_config(&["invoice"])).unwrap();
        assert_eq!(results.len(), 2);
    }
}

#[cfg(test)]
mod test_duplicates_on_a_mapped_share {
    use filefind_common::types::VolumeType;

    use super::*;

    #[test]
    fn files_are_found_by_their_mapped_drive_and_have_its_path() {
        let database = Database::open_in_memory().unwrap();
        let volume = IndexedVolume::new("NAS".into(), r"\\NAS\Share".into(), VolumeType::Network);
        let volume_id = database.upsert_volume(&volume).unwrap();
        for name in ["movie.mkv", "movie.mp4"] {
            let path = format!(r"\\NAS\Share\{name}");
            database
                .insert_file(&FileEntry::new(volume_id, name.into(), path, false))
                .unwrap();
        }
        let mut backend = QueryBackend::from_database_ref(&database);
        backend.path_mappings = HashMap::from([(r"\\nas\share".to_string(), "X:".to_string())]);
        let find = |drives: &[&str]| -> Vec<String> {
            let drives: Vec<String> = drives.iter().map(ToString::to_string).collect();
            let groups = backend
                .find_duplicates(&drives, &DuplicateOptions::default(), |_, _| {})
                .unwrap();
            let mut paths: Vec<String> = groups
                .into_iter()
                .flat_map(|(_, files)| files.into_iter().map(|file| file.full_path))
                .collect();
            paths.sort();
            paths
        };

        for drives in [&["X"][..], &["x:"], &[]] {
            assert_eq!(find(drives), [r"X:\movie.mkv", r"X:\movie.mp4"], "{drives:?}");
        }
        assert_eq!(find(&["C"]), Vec::<String>::new());
    }
}

#[cfg(test)]
mod test_uses_daemon {
    use super::*;

    #[test]
    fn isolated_run_asks_only_the_daemon_that_it_names() {
        for (ipc_path, database_path, expected) in [
            (None, None, true),
            (Some(""), None, true),
            (Some("pipe"), Some("index.redb"), true),
            (None, Some("index.redb"), false),
            (Some(""), Some("index.redb"), false),
        ] {
            let uses_daemon = uses_daemon(|variable| match variable {
                IPC_PATH_ENV => ipc_path.map(OsString::from),
                DATABASE_PATH_ENV => database_path.map(OsString::from),
                _ => None,
            });
            assert_eq!(uses_daemon, expected, "{ipc_path:?} {database_path:?}");
        }
    }
}

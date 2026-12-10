//! Add workflow of the qtorrent binary.
//!
//! Parses the torrent files and adds them to qBittorrent one by one with confirmation,
//! or shows what would be done in dry-run and offline mode.
//! Added torrent files are moved to the downloaded directory and skipped duplicates are trashed.
//! Terminal output lives in `display`, the library events are printed by `printer`,
//! and the interactive questions live in `prompt`.

mod display;
mod pending_state;
mod printer;
mod prompt;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use colored::Colorize;

use cli_tools_dots::DotRenameConfig;
use cli_tools_qtorrent::qbittorrent::is_definite_add_rejection;
use cli_tools_qtorrent::utils;
use cli_tools_qtorrent::{AddEvent, AddObserver, NameSuggester, TorrentAdder, TorrentInfo, TorrentStats};

use crate::QtorrentArgs;
use crate::client;
use crate::config::Config;

use pending_state::{PendingSetupStage, PendingSetupStore, PendingTorrentSetup, server_key};
use printer::EventPrinter;

/// Main handler for adding torrents to qBittorrent.
pub struct QTorrent {
    config: Config,
    names: NameSuggester,
    pending_state_path: Option<PathBuf>,
}

/// Observer forwarding events to `EventPrinter` while durably advancing pending filtered setup stages.
struct FilteredSetupObserver<'a> {
    printer: &'a mut EventPrinter,
    pending_store: &'a mut PendingSetupStore,
    record: Option<PendingTorrentSetup>,
}

impl QTorrent {
    /// Create a new `QTorrent` from command line arguments.
    ///
    /// Loads user configuration and merges it with CLI arguments.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or parsed.
    pub fn new(args: QtorrentArgs) -> Result<Self> {
        let config = Config::from_args(args)?;
        let dot_rename = if config.use_dots_formatting {
            Some(DotRenameConfig::from_user_config()?)
        } else {
            None
        };
        Ok(Self::from_config(config, dot_rename))
    }

    /// Create a `QTorrent` from a finished config and an optional dots formatting config.
    fn from_config(config: Config, dot_rename: Option<DotRenameConfig>) -> Self {
        let names = NameSuggester::new(config.naming.clone(), dot_rename);
        Self {
            config,
            names,
            pending_state_path: None,
        }
    }

    /// Override the persistent pending-setup state file path for isolated tests.
    #[cfg(test)]
    fn with_pending_state_path(mut self, path: PathBuf) -> Self {
        self.pending_state_path = Some(path);
        self
    }

    /// Run the main workflow to add torrents.
    ///
    /// # Errors
    /// Returns an error if torrents cannot be parsed or added.
    pub async fn run(self) -> Result<()> {
        let torrent_paths = self.config.collector.collect()?;
        if torrent_paths.is_empty() {
            bail!("No torrent files found");
        }

        let torrents = self.parse_torrents(&torrent_paths);
        let parse_failed = torrents.len() < torrent_paths.len();

        if torrents.is_empty() {
            println!("{}", "No valid torrents to add".yellow());
            bail!("All input torrents failed to parse");
        }

        let failed = if self.config.dryrun {
            let _ = self.run_dryrun(torrents).await?;
            parse_failed
        } else {
            let stats = self.add_torrents_individually(torrents).await?;
            parse_failed || stats.error > 0
        };
        anyhow::ensure!(!failed, "One or more torrent operations failed");
        Ok(())
    }

    /// Connect to qBittorrent and add torrents one by one with individual confirmation.
    async fn add_torrents_individually(&self, torrents: Vec<TorrentInfo>) -> Result<TorrentStats> {
        self.add_torrents_with_collision_handlers(
            torrents,
            |existing, prompt| self.confirm_downloaded_collision(existing, prompt),
            trash_duplicate_torrent_file,
        )
        .await
    }

    /// Run the add workflow with the supplied confirmation and trash handlers for archive collisions.
    async fn add_torrents_with_collision_handlers(
        &self,
        torrents: Vec<TorrentInfo>,
        confirm_collision: impl Fn(&Path, &str) -> Result<bool>,
        trash_duplicate: impl FnMut(&Path) -> bool,
    ) -> Result<TorrentStats> {
        let mut index_changes = Vec::new();
        let result = self
            .process_torrents_with_handlers(torrents, confirm_collision, trash_duplicate, &mut index_changes)
            .await;
        update_filefind_index(&index_changes);
        result
    }

    /// Execute the torrent add loop while recording completed local `.torrent` moves and removals.
    #[expect(
        clippy::too_many_lines,
        reason = "the loop handles every outcome of one torrent in order"
    )]
    async fn process_torrents_with_handlers(
        &self,
        torrents: Vec<TorrentInfo>,
        confirm_collision: impl Fn(&Path, &str) -> Result<bool>,
        mut trash_duplicate: impl FnMut(&Path) -> bool,
        index_changes: &mut Vec<cli_tools_common::PathChange>,
    ) -> Result<TorrentStats> {
        let mut client = client::connect(&self.config.connection, self.config.verbose).await?;
        let adder = TorrentAdder::new(&client, &self.config.add_options, &self.names);
        let mut printer = EventPrinter::new(self.config.verbose);
        let server = server_key(&self.config.connection.host, self.config.connection.port);
        let mut pending_store = PendingSetupStore::load(self.pending_state_path.as_deref());

        // Get the list of existing torrents to check for duplicates
        let mut existing_torrents: HashMap<_, _> = client
            .get_torrent_list()
            .await?
            .into_iter()
            .map(|(hash, item)| (hash, Some(item.name)))
            .collect();
        if self.config.verbose {
            println!(
                "{} {}",
                "Existing torrents in qBittorrent:".dimmed(),
                existing_torrents.len()
            );
        }

        let total = torrents.len();
        let mut stats = TorrentStats::new(total);

        for (index, mut info) in torrents.into_iter().enumerate() {
            if self.config.verbose {
                println!("{}", "─".repeat(60));
            }

            self.print_torrent_info(&info, index + 1, total);

            if info.all_files_excluded() {
                println!("  {} All files excluded by filters, skipping torrent", "⊘".yellow());
                stats.inc_skipped();
                continue;
            }

            // Determine destination "downloaded" directory once per torrent
            let torrent_path = info.path.clone();
            let downloaded_directory = utils::find_downloaded_directory(&torrent_path);
            let downloaded_collision = downloaded_directory
                .as_deref()
                .and_then(|directory| utils::existing_torrent_in_downloaded(directory, &torrent_path));

            let info_hash = info.info_hash.to_lowercase();
            if let Some(existing_name) = existing_torrents.get(&info_hash) {
                let Some(existing_name) = existing_name else {
                    cli_tools_common::print_yellow!(
                        "Already added, but setup failed earlier in this run. Keeping the input."
                    );
                    stats.inc_skipped();
                    continue;
                };

                if let Some(pending) = pending_store.get(&server, &info_hash).cloned() {
                    println!(
                        "  {} Resuming unfinished filtered setup in qBittorrent for: {}",
                        "↻".cyan(),
                        existing_name.cyan()
                    );
                    let verify_priorities = matches!(
                        pending.stage,
                        PendingSetupStage::SubmitPending | PendingSetupStage::VerifyPriorities
                    );
                    let start_torrent = !pending.keep_paused;
                    let resume_result = {
                        let mut observer = FilteredSetupObserver {
                            printer: &mut printer,
                            pending_store: &mut pending_store,
                            record: Some(pending.clone()),
                        };
                        adder
                            .resume_filtered_setup(
                                &info_hash,
                                &pending.excluded_indices,
                                verify_priorities,
                                start_torrent,
                                &mut observer,
                            )
                            .await
                    };
                    let progress = printer.take_progress();
                    match resume_result {
                        Ok(()) => {
                            pending_store.remove(&server, &info_hash);
                            stats.inc_success(info.included_size);
                            if let Some(directory) = downloaded_directory.as_deref() {
                                move_torrent_file(&torrent_path, directory, index_changes);
                            }
                        }
                        Err(error) => {
                            if verify_priorities && progress.priorities_verified {
                                pending_store.upsert(PendingTorrentSetup {
                                    stage: PendingSetupStage::StartTorrent,
                                    ..pending
                                });
                            }
                            existing_torrents.insert(info_hash, None);
                            stats.inc_error();
                            cli_tools_common::print_error!("{error}");
                        }
                    }
                    continue;
                }

                println!(
                    "  {} Already exists in qBittorrent as: {}",
                    "⊘".yellow(),
                    existing_name.cyan()
                );

                if let Some(existing) = downloaded_collision.as_deref()
                    && !confirm_collision(existing, "Continue anyway?")?
                {
                    println!("{}", "Skipped.".yellow());
                    stats.inc_skipped();
                    if utils::is_duplicate_torrent_file(&torrent_path, existing) && trash_duplicate(&torrent_path) {
                        index_changes.push(cli_tools_common::PathChange::removed_file(torrent_path.clone()));
                    }
                    continue;
                }

                match self
                    .prompt_rename_existing(&info, existing_name, &adder, &mut printer)
                    .await
                {
                    Ok(Some(new_name)) => {
                        existing_torrents.insert(info_hash.clone(), Some(new_name));
                        stats.inc_renamed();
                    }
                    Ok(None) => stats.inc_duplicate(),
                    Err(error) => {
                        cli_tools_common::print_error!("Failed to rename: {error}");
                        stats.inc_error();
                    }
                }

                // The torrent already exists in qBittorrent, so the torrent file has been processed
                if let Some(directory) = downloaded_directory.as_deref() {
                    move_torrent_file(&torrent_path, directory, index_changes);
                }
                continue;
            }

            // If a torrent was removed from qBittorrent externally, clear any stale pending setup record.
            pending_store.remove(&server, &info_hash);

            let add_confirmed_by_collision = if let Some(existing) = downloaded_collision.as_deref() {
                if !confirm_collision(existing, "Add anyway?")? {
                    println!("{}", "Skipped.".yellow());
                    stats.inc_skipped();
                    // Only an identical copy of the downloaded torrent is a duplicate.
                    // A different torrent that happens to share the file name was never added, so it stays.
                    if utils::is_duplicate_torrent_file(&torrent_path, existing) && trash_duplicate(&torrent_path) {
                        index_changes.push(cli_tools_common::PathChange::removed_file(torrent_path.clone()));
                    }
                    continue;
                }
                true
            } else {
                false
            };

            if let Some(new_name) = self.prompt_rename(&info)? {
                info.rename_to = Some(new_name);
            }

            self.print_final_details(&info);

            // Ask for confirmation unless --yes flag is set or the downloaded collision was already confirmed
            let should_add = if self.config.yes || add_confirmed_by_collision {
                true
            } else {
                cli_tools_common::get_user_confirmation("Add this torrent?", true)
                    .map_err(|error| anyhow::anyhow!("Failed to get confirmation: {error}"))?
            };

            if !should_add {
                println!("{}", "Skipped.".yellow());
                stats.inc_skipped();
                continue;
            }

            let display_name = info.display_name().into_owned();
            let excluded_indices = info.excluded_indices.clone();
            let pending_record = if excluded_indices.is_empty() {
                None
            } else {
                let record = PendingTorrentSetup {
                    server: server.clone(),
                    info_hash: info_hash.clone(),
                    excluded_indices: excluded_indices.clone(),
                    keep_paused: self.config.add_options.paused,
                    stage: PendingSetupStage::SubmitPending,
                };
                if let Err(error) = pending_store.try_upsert(record.clone()) {
                    stats.inc_error();
                    cli_tools_common::print_error!(
                        "Could not persist pending filtered setup state before adding torrent: {error:#}"
                    );
                    continue;
                }
                Some(record)
            };

            let add_result = {
                let mut observer = FilteredSetupObserver {
                    printer: &mut printer,
                    pending_store: &mut pending_store,
                    record: pending_record.clone(),
                };
                adder.add(info, &mut observer).await
            };
            let progress = printer.take_progress();
            if progress.add_acknowledged {
                existing_torrents.insert(info_hash.clone(), add_result.is_ok().then_some(display_name));
            }
            match add_result {
                Ok(size) => {
                    pending_store.remove(&server, &info_hash);
                    stats.inc_success(size);
                    if let Some(directory) = downloaded_directory.as_deref() {
                        move_torrent_file(&torrent_path, directory, index_changes);
                    }
                }
                Err(error) => {
                    if let Some(record) = pending_record {
                        if progress.add_acknowledged {
                            let stage = if progress.priorities_verified {
                                PendingSetupStage::StartTorrent
                            } else {
                                PendingSetupStage::VerifyPriorities
                            };
                            pending_store.upsert(PendingTorrentSetup { stage, ..record });
                        } else if is_definite_add_rejection(&error) {
                            pending_store.remove(&server, &info_hash);
                        } else if let Ok(current_torrents) = client.get_torrent_list().await {
                            if current_torrents.contains_key(&info_hash) {
                                pending_store.upsert(PendingTorrentSetup {
                                    stage: PendingSetupStage::VerifyPriorities,
                                    ..record
                                });
                                existing_torrents.insert(info_hash, None);
                            } else {
                                pending_store.remove(&server, &info_hash);
                            }
                        }
                    }
                    stats.inc_error();
                    cli_tools_common::print_error!("{error}");
                }
            }
        }

        client::logout(&mut client).await;

        printer::print_summary(&stats);

        Ok(stats)
    }

    /// Show what would be added and report whether at least one torrent would be submitted.
    async fn run_dryrun(self, torrents: Vec<TorrentInfo>) -> Result<bool> {
        let torrents_with_names = self.preview_torrents(torrents);

        let existing_torrents = if self.config.offline {
            None
        } else if !self.config.connection.has_credentials() {
            cli_tools_common::print_yellow!("No credentials configured. Use --offline to skip qBittorrent connection.");
            None
        } else {
            match client::connect(&self.config.connection, self.config.verbose).await {
                Ok(mut client) => {
                    let existing_torrents = client.get_torrent_list().await;
                    client::logout(&mut client).await;
                    Some(existing_torrents?)
                }
                Err(error) => {
                    cli_tools_common::print_yellow!("Failed to connect: {error}");
                    None
                }
            }
        };

        Ok(self.print_dryrun_summary(&torrents_with_names, existing_torrents.as_ref()))
    }

    /// Prepare names for the dry run without asking interactive questions.
    fn preview_torrents(&self, torrents: Vec<TorrentInfo>) -> Vec<TorrentInfo> {
        if self.config.yes && !self.config.auto_rename {
            return torrents;
        }

        torrents
            .into_iter()
            .map(|mut info| {
                let (suggested, _) = self.names.rename_options(&info);
                if !suggested.is_empty() {
                    info.rename_to = Some(suggested);
                }
                info
            })
            .collect()
    }

    /// Parse all torrent files and resolve tags for each, printing the files that fail to parse.
    fn parse_torrents(&self, torrent_paths: &[std::path::PathBuf]) -> Vec<TorrentInfo> {
        let parsed =
            cli_tools_qtorrent::parse_torrents(torrent_paths, &self.config.file_filter, &self.config.tag_rules);
        for (path, error) in &parsed.failures {
            cli_tools_common::print_error!("Failed to parse {}: {error:#}", path.display());
        }
        parsed.torrents
    }
}

impl AddObserver for FilteredSetupObserver<'_> {
    fn on_event(&mut self, event: AddEvent<'_>) {
        if let Some(record) = self.record.as_mut() {
            match event {
                AddEvent::Added { .. } if record.stage == PendingSetupStage::SubmitPending => {
                    record.stage = PendingSetupStage::VerifyPriorities;
                    self.pending_store.upsert(record.clone());
                }
                AddEvent::ExcludedFilesSkipped(_) if record.stage != PendingSetupStage::StartTorrent => {
                    record.stage = PendingSetupStage::StartTorrent;
                    self.pending_store.upsert(record.clone());
                }
                _ => {}
            }
        }
        self.printer.on_event(event);
    }
}

/// Move the torrent file into the downloaded directory, log the outcome, and record actual index changes.
///
/// Errors are reported as warnings. They do not abort the surrounding workflow.
fn move_torrent_file(
    torrent_path: &Path,
    downloaded_directory: &Path,
    index_changes: &mut Vec<cli_tools_common::PathChange>,
) {
    match utils::archive_torrent_to_downloaded(torrent_path, downloaded_directory) {
        Ok(utils::ArchiveOutcome::Moved(destination)) => {
            index_changes.push(cli_tools_common::PathChange::moved_file(
                torrent_path.to_path_buf(),
                destination.clone(),
            ));
            println!(
                "  {} Moved torrent file to: {}",
                "\u{2192}".green(),
                destination.display().to_string().cyan()
            );
        }
        Ok(utils::ArchiveOutcome::RemovedDuplicate(destination)) => {
            index_changes.push(cli_tools_common::PathChange::removed_file(torrent_path.to_path_buf()));
            println!(
                "  {} Removed duplicate torrent file already archived at: {}",
                "\u{2192}".green(),
                destination.display().to_string().cyan()
            );
        }
        Ok(utils::ArchiveOutcome::AlreadyInPlace(destination)) => {
            println!(
                "  {} Torrent file already in downloaded directory: {}",
                "\u{2192}".green(),
                destination.display().to_string().cyan()
            );
        }
        Err(error) => {
            cli_tools_common::print_yellow!("Failed to move torrent file to downloaded directory: {error}");
        }
    }
}

/// Move a skipped duplicate torrent file to the trash and return whether it was removed.
///
/// Errors are reported as warnings. They do not abort the surrounding workflow.
fn trash_duplicate_torrent_file(torrent_path: &Path) -> bool {
    match cli_tools_common::move_to_trash(torrent_path) {
        Ok(()) => {
            println!(
                "  {} Trashed duplicate torrent file: {}",
                "\u{1f5d1}".yellow(),
                torrent_path.display().to_string().cyan()
            );
            true
        }
        Err(error) => {
            cli_tools_common::print_yellow!(
                "Failed to trash duplicate torrent file {}: {error}",
                torrent_path.display()
            );
            false
        }
    }
}

/// Queue completed local `.torrent` moves and removals for the filefind daemon, if an index exists.
fn update_filefind_index(changes: &[cli_tools_common::PathChange]) {
    if cfg!(test) || changes.is_empty() {
        return;
    }
    for warning in filefind_common::enqueue_default(changes) {
        cli_tools_common::print_yellow!("Could not update filefind index: {warning}");
    }
}

#[cfg(test)]
mod test_add_workflow {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use clap::Parser;
    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use cli_tools_qtorrent::torrent::{Info, Torrent};
    use cli_tools_qtorrent::{FileFilter, parse_torrent};

    use crate::config::QtorrentConfig;
    use crate::test_server::{Route, route, serve};

    use super::*;

    /// Directory holding one single-file torrent and an empty `downloaded` directory beside it.
    struct TorrentDirectory {
        _temp_directory: TempDir,
        root: PathBuf,
        torrent_path: PathBuf,
    }

    impl TorrentDirectory {
        fn new() -> Self {
            let temp_directory = TempDir::new().expect("should create temp directory");
            let root = temp_directory.path().join("torrents");
            std::fs::create_dir_all(root.join(utils::DOWNLOADED_DIRECTORY_NAME))
                .expect("should create downloaded directory");
            let mut torrent = Torrent::default();
            torrent.announce = Some("http://tracker.example.com/announce".to_string());
            torrent.info = Info {
                name: Some("Example.Video.mp4".to_string()),
                length: Some(1_000_000),
                piece_length: 262_144,
                pieces: ByteBuf::from(vec![0_u8; 20]),
                ..Info::default()
            };
            let torrent_path = root.join("Example.Video.torrent");
            std::fs::write(
                &torrent_path,
                serde_bencode::to_bytes(&torrent).expect("should serialize torrent"),
            )
            .expect("should write torrent file");
            Self {
                _temp_directory: temp_directory,
                root,
                torrent_path,
            }
        }

        fn moved_torrent_path(&self) -> PathBuf {
            self.root
                .join(utils::DOWNLOADED_DIRECTORY_NAME)
                .join("Example.Video.torrent")
        }

        fn info_hash(&self) -> String {
            parse_torrent(&self.torrent_path, &FileFilter::default(), None)
                .expect("should parse torrent")
                .info_hash
        }

        fn make_filtered(&self, release_name: &str) -> Result<()> {
            let mut torrent = Torrent::from_buffer(&std::fs::read(&self.torrent_path)?)?;
            torrent.info.name = Some(release_name.to_owned());
            torrent.info.length = None;
            torrent.info.files = Some(vec![
                cli_tools_qtorrent::torrent::File {
                    length: 1_000_000,
                    path: vec!["movie.mp4".to_owned()],
                    ..Default::default()
                },
                cli_tools_qtorrent::torrent::File {
                    length: 10_000,
                    path: vec!["cover.jpg".to_owned()],
                    ..Default::default()
                },
            ]);
            std::fs::write(&self.torrent_path, serde_bencode::to_bytes(&torrent)?)?;
            Ok(())
        }
    }

    fn qtorrent(arguments: &[&str]) -> QTorrent {
        let args = QtorrentArgs::try_parse_from(arguments).expect("arguments should parse");
        QTorrent::from_config(
            Config::from_args_with_user_config(args, QtorrentConfig::default()),
            None,
        )
    }

    /// `QTorrent` for the directory, connecting to the given local port with credentials and `--yes`.
    fn connected_qtorrent(directory: &TorrentDirectory, port: u16, extra: &[&str]) -> QTorrent {
        let root = directory.root.to_string_lossy().into_owned();
        let port = port.to_string();
        let mut arguments = vec![
            "qtorrent",
            root.as_str(),
            "-H",
            "127.0.0.1",
            "-P",
            port.as_str(),
            "-u",
            "user",
            "-w",
            "password",
            "--yes",
            "--verbose",
        ];
        arguments.extend_from_slice(extra);
        qtorrent(&arguments)
    }

    fn session_routes(torrent_list: String) -> Vec<Route> {
        vec![
            route("/api/v2/auth/login", 200, "Ok."),
            route("/api/v2/auth/logout", 200, ""),
            route("/api/v2/app/version", 200, "v5.0.0"),
            route("/api/v2/app/webapiVersion", 200, "2.11.2"),
            route("/api/v2/torrents/info", 200, torrent_list),
            route("/api/v2/torrents/add", 200, "Ok."),
        ]
    }

    fn torrent_list_with(info_hash: &str) -> String {
        format!(
            r#"[{{"hash":"{info_hash}","name":"Existing Name","added_on":1,"completion_on":-1,"progress":0.0,"ratio":0.0,"save_path":"/downloads","size":1000000,"tags":""}}]"#
        )
    }

    #[tokio::test]
    async fn adds_a_new_torrent_and_moves_the_file_to_downloaded() -> Result<()> {
        let directory = TorrentDirectory::new();
        let port = serve(session_routes("[]".to_string())).await;

        connected_qtorrent(&directory, port, &[]).run().await?;

        assert!(!directory.torrent_path.exists());
        assert!(directory.moved_torrent_path().is_file());
        Ok(())
    }

    #[tokio::test]
    async fn a_json_acknowledged_add_moves_the_file_to_downloaded() -> Result<()> {
        let directory = TorrentDirectory::new();
        let mut routes = session_routes("[]".to_string());
        routes.retain(|route| route.path() != "/api/v2/torrents/add");
        let reply = format!(
            r#"{{"added_torrent_ids":["{}"],"failure_count":0,"pending_count":0,"success_count":1}}"#,
            directory.info_hash()
        );
        routes.push(route("/api/v2/torrents/add", 200, reply));
        let port = serve(routes).await;

        connected_qtorrent(&directory, port, &[]).run().await?;

        assert!(!directory.torrent_path.exists());
        assert!(directory.moved_torrent_path().is_file());
        Ok(())
    }

    #[tokio::test]
    async fn identical_hashes_are_only_submitted_once_per_run() -> Result<()> {
        let directory = TorrentDirectory::new();
        let second_path = directory.root.join("Other.Name.torrent");
        std::fs::copy(&directory.torrent_path, &second_path)?;
        let submissions = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&submissions);
        let port = crate::test_server::serve_with(session_routes("[]".to_owned()), move |request| {
            if request.starts_with("POST /api/v2/torrents/add ") {
                recorded.fetch_add(1, Ordering::Relaxed);
            }
            None
        })
        .await;

        connected_qtorrent(&directory, port, &[]).run().await?;

        assert_eq!(submissions.load(Ordering::Relaxed), 1);
        assert!(directory.moved_torrent_path().is_file());
        assert!(!second_path.exists());
        assert!(
            directory
                .root
                .join(utils::DOWNLOADED_DIRECTORY_NAME)
                .join("Other.Name.torrent")
                .is_file()
        );
        Ok(())
    }

    #[tokio::test]
    async fn existing_torrent_is_not_added_again_but_the_file_is_moved() -> Result<()> {
        let directory = TorrentDirectory::new();
        let mut routes = session_routes(torrent_list_with(&directory.info_hash()));
        routes.retain(|route| !route.path().starts_with("/api/v2/torrents/add"));
        let port = serve(routes).await;

        connected_qtorrent(&directory, port, &[]).run().await?;

        assert!(directory.moved_torrent_path().is_file());
        Ok(())
    }

    #[tokio::test]
    async fn failed_add_keeps_the_torrent_file_in_place() -> Result<()> {
        let directory = TorrentDirectory::new();
        let mut routes = session_routes("[]".to_string());
        routes.retain(|route| !route.path().starts_with("/api/v2/torrents/add"));
        routes.push(route("/api/v2/torrents/add", 415, ""));
        let port = serve(routes).await;

        assert!(connected_qtorrent(&directory, port, &[]).run().await.is_err());

        assert!(directory.torrent_path.is_file());
        assert!(!directory.moved_torrent_path().exists());
        Ok(())
    }

    #[tokio::test]
    async fn declined_archive_collision_trashes_only_identical_bytes() -> Result<()> {
        for identical in [true, false] {
            let directory = TorrentDirectory::new();
            let source_bytes = std::fs::read(&directory.torrent_path)?;
            let archive = directory.moved_torrent_path();
            if identical {
                std::fs::write(&archive, &source_bytes)?;
            } else {
                let mut archived_torrent = Torrent::from_buffer(&source_bytes)?;
                archived_torrent.announce = Some("http://other.example.com/announce".to_owned());
                std::fs::write(&archive, serde_bencode::to_bytes(&archived_torrent)?)?;
            }
            for already_added in [false, true] {
                let listing = if already_added {
                    torrent_list_with(&directory.info_hash())
                } else {
                    "[]".to_owned()
                };
                let port = serve(session_routes(listing)).await;
                let application = connected_qtorrent(&directory, port, &[]);
                let torrents = application.parse_torrents(std::slice::from_ref(&directory.torrent_path));
                let mut trash_requested = Vec::new();
                application
                    .add_torrents_with_collision_handlers(
                        torrents,
                        |path, _| {
                            assert_eq!(path, archive);
                            Ok(false)
                        },
                        |path| {
                            trash_requested.push(path.to_path_buf());
                            true
                        },
                    )
                    .await?;

                assert_eq!(
                    trash_requested.len(),
                    usize::from(identical),
                    "already added: {already_added}"
                );
                assert_eq!(std::fs::read(&directory.torrent_path)?, source_bytes);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn unacknowledged_add_keeps_the_torrent_file_in_place() -> Result<()> {
        let directory = TorrentDirectory::new();
        let mut routes = session_routes("[]".to_string());
        routes.retain(|route| route.path() != "/api/v2/torrents/add");
        routes.push(route("/api/v2/torrents/add", 200, "<html>Sign in</html>"));
        let port = serve(routes).await;

        assert!(connected_qtorrent(&directory, port, &[]).run().await.is_err());

        assert!(directory.torrent_path.is_file());
        assert!(!directory.moved_torrent_path().exists());
        Ok(())
    }

    #[tokio::test]
    async fn dryrun_with_connection_reports_existing_torrents_without_changes() -> Result<()> {
        let directory = TorrentDirectory::new();
        let port = serve(session_routes(torrent_list_with(&directory.info_hash()))).await;

        connected_qtorrent(&directory, port, &["--dryrun"]).run().await?;

        assert!(directory.torrent_path.is_file());
        Ok(())
    }

    #[test]
    fn yes_preview_keeps_the_same_name_as_execution() -> Result<()> {
        let directory = TorrentDirectory::new();
        let friendly_path = directory.root.join("Friendly.torrent");
        std::fs::rename(&directory.torrent_path, &friendly_path)?;
        let application = connected_qtorrent(&directory, 1, &["--dryrun"]);
        let torrents = application.parse_torrents(&[friendly_path]);
        let execution_name = application.prompt_rename(&torrents[0])?;
        let preview = application.preview_torrents(torrents);
        assert_eq!(preview[0].rename_to, execution_name);
        assert_eq!(preview[0].display_name(), "Example.Video.mp4");
        Ok(())
    }

    #[tokio::test]
    async fn connected_dryrun_reports_a_failed_duplicate_lookup() {
        let directory = TorrentDirectory::new();
        let mut routes = session_routes("[]".to_owned());
        routes.retain(|route| route.path() != "/api/v2/torrents/info");
        routes.push(route("/api/v2/torrents/info", 500, "[]"));
        let port = serve(routes).await;
        let error = connected_qtorrent(&directory, port, &["--dryrun"])
            .run()
            .await
            .expect_err("a connected preview must report duplicate lookup failure");
        assert!(error.to_string().contains("500"), "{error}");
        assert!(directory.torrent_path.is_file());
    }

    #[tokio::test]
    async fn dryrun_does_not_double_count_existing_fully_excluded_torrents() -> Result<()> {
        let directory = TorrentDirectory::new();
        let mut torrent = Torrent::from_buffer(&std::fs::read(&directory.torrent_path)?)?;
        torrent.info.length = None;
        torrent.info.files = Some(vec![cli_tools_qtorrent::torrent::File {
            length: 1_000_000,
            path: vec!["cover.jpg".to_owned()],
            ..Default::default()
        }]);
        std::fs::write(&directory.torrent_path, serde_bencode::to_bytes(&torrent)?)?;
        let port = serve(session_routes(torrent_list_with(&directory.info_hash()))).await;
        let application = connected_qtorrent(&directory, port, &["--dryrun"]);
        let torrents = application.parse_torrents(std::slice::from_ref(&directory.torrent_path));
        assert!(torrents[0].all_files_excluded());

        application.run().await?;

        assert!(directory.torrent_path.is_file());
        Ok(())
    }

    #[tokio::test]
    async fn offline_and_unreachable_dryruns_still_print_the_summary() -> Result<()> {
        let directory = TorrentDirectory::new();
        let root = directory.root.to_string_lossy().into_owned();
        let unused_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("should bind a local port");
            listener.local_addr().expect("should have a local address").port()
        };

        qtorrent(&["qtorrent", &root, "--offline", "--verbose"]).run().await?;
        qtorrent(&["qtorrent", &root, "--dryrun"]).run().await?;
        connected_qtorrent(&directory, unused_port, &["--dryrun"]).run().await?;

        assert!(directory.torrent_path.is_file());
        Ok(())
    }

    #[tokio::test]
    async fn adding_without_credentials_or_torrents_fails() {
        let directory = TorrentDirectory::new();
        let root = directory.root.to_string_lossy().into_owned();
        let empty = TempDir::new().expect("should create temp directory");
        let empty_root = empty.path().to_string_lossy().into_owned();

        let credentials_error = qtorrent(&["qtorrent", &root, "--yes"])
            .run()
            .await
            .expect_err("should fail");
        let empty_error = qtorrent(&["qtorrent", &empty_root, "--yes"])
            .run()
            .await
            .expect_err("should fail");

        assert!(credentials_error.to_string().contains("credentials not configured"));
        assert!(empty_error.to_string().contains("No torrent files found"));
    }

    /// Stateful loopback mock tracking filtered-add retries across invocations.
    struct FilteredRetryHarness {
        directory: TorrentDirectory,
        port: u16,
        fail_files: Arc<AtomicBool>,
        fail_start: Arc<AtomicBool>,
        add_count: Arc<AtomicUsize>,
        prio_count: Arc<AtomicUsize>,
        start_count: Arc<AtomicUsize>,
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl FilteredRetryHarness {
        async fn start(release_name: &str) -> Result<Self> {
            let directory = TorrentDirectory::new();
            let mut torrent = Torrent::from_buffer(&std::fs::read(&directory.torrent_path)?)?;
            torrent.info.name = Some(release_name.to_owned());
            torrent.info.length = None;
            torrent.info.files = Some(vec![
                cli_tools_qtorrent::torrent::File {
                    length: 1_000_000,
                    path: vec!["movie.mp4".to_owned()],
                    ..Default::default()
                },
                cli_tools_qtorrent::torrent::File {
                    length: 10_000,
                    path: vec!["cover.jpg".to_owned()],
                    ..Default::default()
                },
            ]);
            std::fs::write(&directory.torrent_path, serde_bencode::to_bytes(&torrent)?)?;
            let list_after_add = torrent_list_with(&directory.info_hash());
            let files_json = format!(
                r#"[{{"index":0,"name":"{release_name}/movie.mp4","priority":1,"size":1000000}},{{"index":1,"name":"{release_name}/cover.jpg","priority":0,"size":10000}}]"#
            );

            let added = Arc::new(AtomicBool::new(false));
            let fail_files = Arc::new(AtomicBool::new(true));
            let fail_start = Arc::new(AtomicBool::new(false));
            let add_count = Arc::new(AtomicUsize::new(0));
            let prio_count = Arc::new(AtomicUsize::new(0));
            let start_count = Arc::new(AtomicUsize::new(0));
            let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));

            let port = crate::test_server::serve_with(session_routes("[]".to_owned()), {
                let added = Arc::clone(&added);
                let fail_files = Arc::clone(&fail_files);
                let fail_start = Arc::clone(&fail_start);
                let add_count = Arc::clone(&add_count);
                let prio_count = Arc::clone(&prio_count);
                let start_count = Arc::clone(&start_count);
                let events = Arc::clone(&events);
                move |request| {
                    if request.starts_with("GET /api/v2/torrents/info") {
                        let body = if added.load(Ordering::SeqCst) {
                            list_after_add.clone()
                        } else {
                            "[]".to_owned()
                        };
                        return Some(route("/api/v2/torrents/info", 200, body));
                    }
                    if request.starts_with("POST /api/v2/torrents/add ") {
                        add_count.fetch_add(1, Ordering::SeqCst);
                        added.store(true, Ordering::SeqCst);
                        events.lock().unwrap().push("add");
                        return Some(route("/api/v2/torrents/add", 200, "Ok."));
                    }
                    if request.starts_with("POST /api/v2/torrents/filePrio") {
                        prio_count.fetch_add(1, Ordering::SeqCst);
                        events.lock().unwrap().push("filePrio");
                        return Some(route("/api/v2/torrents/filePrio", 200, ""));
                    }
                    if request.starts_with("GET /api/v2/torrents/files") {
                        events.lock().unwrap().push("files");
                        return Some(if fail_files.load(Ordering::SeqCst) {
                            route("/api/v2/torrents/files", 500, "")
                        } else {
                            route("/api/v2/torrents/files", 200, files_json.clone())
                        });
                    }
                    if request.starts_with("POST /api/v2/torrents/start") {
                        start_count.fetch_add(1, Ordering::SeqCst);
                        events.lock().unwrap().push("start");
                        return Some(if fail_start.load(Ordering::SeqCst) {
                            route("/api/v2/torrents/start", 500, "")
                        } else {
                            route("/api/v2/torrents/start", 200, "")
                        });
                    }
                    None
                }
            })
            .await;

            Ok(Self {
                directory,
                port,
                fail_files,
                fail_start,
                add_count,
                prio_count,
                start_count,
                events,
            })
        }

        fn state_path(&self) -> PathBuf {
            self.directory.root.join("pending-setup.json")
        }

        fn app(&self, extra: &[&str]) -> QTorrent {
            connected_qtorrent(&self.directory, self.port, extra).with_pending_state_path(self.state_path())
        }
    }

    #[tokio::test]
    async fn resumes_unfinished_filtered_add_across_runs_without_resubmitting_or_prematurely_archiving() -> Result<()> {
        let harness = FilteredRetryHarness::start("Release").await?;
        harness.fail_start.store(true, Ordering::SeqCst);

        // Run 1: add is acknowledged, then priority verification fails. Input stays in place.
        assert!(harness.app(&[]).run().await.is_err());
        assert_eq!(harness.add_count.load(Ordering::SeqCst), 1);
        assert!(harness.directory.torrent_path.is_file());
        assert!(!harness.directory.moved_torrent_path().exists());

        // Run 2: priority verification succeeds, then start fails. Must not resubmit or archive yet.
        harness.fail_files.store(false, Ordering::SeqCst);
        assert!(harness.app(&[]).run().await.is_err());
        assert_eq!(harness.add_count.load(Ordering::SeqCst), 1);
        assert!(harness.prio_count.load(Ordering::SeqCst) >= 1);
        assert_eq!(harness.start_count.load(Ordering::SeqCst), 1);
        let run2_events = harness.events.lock().unwrap().clone();
        let last_file_prio = run2_events.iter().rposition(|event| *event == "filePrio").unwrap();
        let first_start = run2_events.iter().position(|event| *event == "start").unwrap();
        assert!(last_file_prio < first_start, "events: {run2_events:?}");
        assert!(harness.directory.torrent_path.is_file());
        assert!(!harness.directory.moved_torrent_path().exists());
        let prio_after_run_2 = harness.prio_count.load(Ordering::SeqCst);

        // Run 3: start succeeds without re-running filePrio or add, and archives the input file.
        harness.fail_start.store(false, Ordering::SeqCst);
        harness.app(&[]).run().await?;
        assert_eq!(harness.add_count.load(Ordering::SeqCst), 1);
        assert_eq!(harness.prio_count.load(Ordering::SeqCst), prio_after_run_2);
        assert_eq!(harness.start_count.load(Ordering::SeqCst), 2);
        assert!(!harness.directory.torrent_path.exists());
        assert!(harness.directory.moved_torrent_path().is_file());
        assert!(!harness.state_path().exists());
        Ok(())
    }

    #[tokio::test]
    async fn resumed_paused_filtered_add_respects_original_paused_intent_and_ignores_ordinary_duplicates() -> Result<()>
    {
        let harness = FilteredRetryHarness::start("PausedRelease").await?;

        // Run 1 with --paused fails priority verification.
        assert!(harness.app(&["--paused"]).run().await.is_err());
        assert!(harness.directory.torrent_path.is_file());

        // Run 2 without --paused still honors the original paused intent: verifies priorities, never starts, archives.
        harness.fail_files.store(false, Ordering::SeqCst);
        harness.app(&[]).run().await?;
        assert!(harness.prio_count.load(Ordering::SeqCst) >= 1);
        assert_eq!(harness.start_count.load(Ordering::SeqCst), 0);
        assert!(harness.directory.moved_torrent_path().is_file());

        // Ordinary duplicate (no pending record): must not receive filePrio or start requests.
        let prio_before_duplicate = harness.prio_count.load(Ordering::SeqCst);
        std::fs::copy(harness.directory.moved_torrent_path(), &harness.directory.torrent_path)?;
        std::fs::remove_file(harness.directory.moved_torrent_path())?;
        harness.app(&[]).run().await?;
        assert_eq!(harness.prio_count.load(Ordering::SeqCst), prio_before_duplicate);
        assert_eq!(harness.start_count.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborted_paused_filtered_add_recovers_on_restart_from_persisted_intent() -> Result<()> {
        let directory = TorrentDirectory::new();
        directory.make_filtered("CrashPaused")?;

        let list_after_add = torrent_list_with(&directory.info_hash());
        let files_json = r#"[{"index":0,"name":"CrashPaused/movie.mp4","priority":1,"size":1000000},{"index":1,"name":"CrashPaused/cover.jpg","priority":0,"size":10000}]"#;

        let added = Arc::new(AtomicBool::new(false));
        let stall_first_files = Arc::new(AtomicBool::new(true));
        let add_count = Arc::new(AtomicUsize::new(0));
        let prio_count = Arc::new(AtomicUsize::new(0));
        let start_count = Arc::new(AtomicUsize::new(0));
        let (hit_tx, hit_rx) = tokio::sync::oneshot::channel::<()>();
        let hit_tx = Arc::new(Mutex::new(Some(hit_tx)));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let port = crate::test_server::serve_with(session_routes("[]".to_owned()), {
            let added = Arc::clone(&added);
            let stall_first_files = Arc::clone(&stall_first_files);
            let add_count = Arc::clone(&add_count);
            let prio_count = Arc::clone(&prio_count);
            let start_count = Arc::clone(&start_count);
            let hit_tx = Arc::clone(&hit_tx);
            let release_rx = Arc::clone(&release_rx);
            move |request| {
                if request.starts_with("GET /api/v2/torrents/info") {
                    let body = if added.load(Ordering::SeqCst) {
                        list_after_add.clone()
                    } else {
                        "[]".to_owned()
                    };
                    return Some(route("/api/v2/torrents/info", 200, body));
                }
                if request.starts_with("POST /api/v2/torrents/add ") {
                    add_count.fetch_add(1, Ordering::SeqCst);
                    added.store(true, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/add", 200, "Ok."));
                }
                if request.starts_with("POST /api/v2/torrents/filePrio") {
                    prio_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/filePrio", 200, ""));
                }
                if request.starts_with("GET /api/v2/torrents/files") {
                    if stall_first_files.swap(false, Ordering::SeqCst) {
                        let sender = hit_tx.lock().unwrap().take();
                        if let Some(sender) = sender {
                            let _ = sender.send(());
                        }
                        let _ = release_rx
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(5));
                    }
                    return Some(route("/api/v2/torrents/files", 200, files_json));
                }
                if request.starts_with("POST /api/v2/torrents/start") {
                    start_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/start", 200, ""));
                }
                None
            }
        })
        .await;

        let state_path = directory.root.join("pending-setup.json");

        // Run 1 (--paused): abort after server accepts paused filtered add, before priority verification returns.
        let run1 = connected_qtorrent(&directory, port, &["--paused"]).with_pending_state_path(state_path.clone());
        let handle = tokio::spawn(run1.run());
        hit_rx.await.expect("should reach priority verification");
        handle.abort();
        let join_error = handle.await.expect_err("task should be cancelled");
        assert!(join_error.is_cancelled());
        let _ = release_tx.send(());

        // Input is still in place and pending state is already persisted before restart.
        assert_eq!(add_count.load(Ordering::SeqCst), 1);
        assert!(directory.torrent_path.is_file());
        assert!(!directory.moved_torrent_path().exists());
        assert!(
            state_path.is_file(),
            "pending setup intent must be persisted before add"
        );

        // Run 2 (fresh instance, without --paused): verifies exclusions, keeps paused, does not re-add, archives.
        connected_qtorrent(&directory, port, &[])
            .with_pending_state_path(state_path.clone())
            .run()
            .await?;

        assert_eq!(add_count.load(Ordering::SeqCst), 1);
        assert!(prio_count.load(Ordering::SeqCst) >= 1);
        assert_eq!(start_count.load(Ordering::SeqCst), 0);
        assert!(!directory.torrent_path.exists());
        assert!(directory.moved_torrent_path().is_file());
        assert!(!state_path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_pending_state_storage_blocks_filtered_submission() -> Result<()> {
        let harness = FilteredRetryHarness::start("UnwritableState").await?;
        let directory_as_state_path = harness.directory.root.join("state-dir");
        std::fs::create_dir_all(&directory_as_state_path)?;

        let result = connected_qtorrent(&harness.directory, harness.port, &[])
            .with_pending_state_path(directory_as_state_path)
            .run()
            .await;

        assert!(result.is_err());
        assert_eq!(harness.add_count.load(Ordering::SeqCst), 0);
        assert!(harness.directory.torrent_path.is_file());
        assert!(!harness.directory.moved_torrent_path().exists());
        Ok(())
    }

    #[tokio::test]
    async fn rejected_filtered_add_clears_intent_and_never_reconfigures_unrelated_duplicate() -> Result<()> {
        let directory = TorrentDirectory::new();
        directory.make_filtered("RejectedFiltered")?;

        let list_with_unrelated = torrent_list_with(&directory.info_hash());
        let unrelated_appeared = Arc::new(AtomicBool::new(false));
        let prio_count = Arc::new(AtomicUsize::new(0));
        let start_count = Arc::new(AtomicUsize::new(0));

        let port = crate::test_server::serve_with(session_routes("[]".to_owned()), {
            let unrelated_appeared = Arc::clone(&unrelated_appeared);
            let prio_count = Arc::clone(&prio_count);
            let start_count = Arc::clone(&start_count);
            move |request| {
                if request.starts_with("GET /api/v2/torrents/info") {
                    let body = if unrelated_appeared.load(Ordering::SeqCst) {
                        list_with_unrelated.clone()
                    } else {
                        "[]".to_owned()
                    };
                    return Some(route("/api/v2/torrents/info", 200, body));
                }
                if request.starts_with("POST /api/v2/torrents/add ") {
                    unrelated_appeared.store(true, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/add", 409, ""));
                }
                if request.starts_with("POST /api/v2/torrents/filePrio") {
                    prio_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/filePrio", 200, ""));
                }
                if request.starts_with("POST /api/v2/torrents/start") {
                    start_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/start", 200, ""));
                }
                None
            }
        })
        .await;

        let state_path = directory.root.join("pending-setup.json");
        let run1 = connected_qtorrent(&directory, port, &[])
            .with_pending_state_path(state_path.clone())
            .run()
            .await;
        assert!(run1.is_err());
        assert!(!state_path.exists(), "definite rejection must clear pending intent");
        assert!(directory.torrent_path.is_file());

        // Subsequent run sees the unrelated torrent as an ordinary duplicate: no filePrio or start.
        connected_qtorrent(&directory, port, &[])
            .with_pending_state_path(state_path)
            .run()
            .await?;
        assert_eq!(prio_count.load(Ordering::SeqCst), 0);
        assert_eq!(start_count.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_filtered_add_reconciles_against_server_state_and_recovers_on_restart() -> Result<()> {
        let directory = TorrentDirectory::new();
        directory.make_filtered("AmbiguousFiltered")?;

        let list_after_add = torrent_list_with(&directory.info_hash());
        let files_json = r#"[{"index":0,"name":"AmbiguousFiltered/movie.mp4","priority":1,"size":1000000},{"index":1,"name":"AmbiguousFiltered/cover.jpg","priority":0,"size":10000}]"#;

        let added = Arc::new(AtomicBool::new(false));
        let add_count = Arc::new(AtomicUsize::new(0));
        let prio_count = Arc::new(AtomicUsize::new(0));
        let start_count = Arc::new(AtomicUsize::new(0));

        let port = crate::test_server::serve_with(session_routes("[]".to_owned()), {
            let added = Arc::clone(&added);
            let add_count = Arc::clone(&add_count);
            let prio_count = Arc::clone(&prio_count);
            let start_count = Arc::clone(&start_count);
            move |request| {
                if request.starts_with("GET /api/v2/torrents/info") {
                    let body = if added.load(Ordering::SeqCst) {
                        list_after_add.clone()
                    } else {
                        "[]".to_owned()
                    };
                    return Some(route("/api/v2/torrents/info", 200, body));
                }
                if request.starts_with("POST /api/v2/torrents/add ") {
                    add_count.fetch_add(1, Ordering::SeqCst);
                    added.store(true, Ordering::SeqCst);
                    // Simulate an ambiguous 502/unacknowledged reply even though the server accepted it.
                    return Some(route("/api/v2/torrents/add", 502, "Bad Gateway"));
                }
                if request.starts_with("POST /api/v2/torrents/filePrio") {
                    prio_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/filePrio", 200, ""));
                }
                if request.starts_with("GET /api/v2/torrents/files") {
                    return Some(route("/api/v2/torrents/files", 200, files_json));
                }
                if request.starts_with("POST /api/v2/torrents/start") {
                    start_count.fetch_add(1, Ordering::SeqCst);
                    return Some(route("/api/v2/torrents/start", 200, ""));
                }
                None
            }
        })
        .await;

        let state_path = directory.root.join("pending-setup.json");

        // Run 1: server accepted the torrent, but the reply was ambiguous.
        // Input stays in place and intent remains persisted.
        assert!(
            connected_qtorrent(&directory, port, &[])
                .with_pending_state_path(state_path.clone())
                .run()
                .await
                .is_err()
        );
        assert_eq!(add_count.load(Ordering::SeqCst), 1);
        assert!(directory.torrent_path.is_file());
        assert!(state_path.is_file());

        // Run 2: fresh instance reconciles against server state, verifies exclusions, starts, and archives.
        connected_qtorrent(&directory, port, &[])
            .with_pending_state_path(state_path.clone())
            .run()
            .await?;
        assert_eq!(add_count.load(Ordering::SeqCst), 1);
        assert!(prio_count.load(Ordering::SeqCst) >= 1);
        assert_eq!(start_count.load(Ordering::SeqCst), 1);
        assert!(directory.moved_torrent_path().is_file());
        assert!(!state_path.exists());
        Ok(())
    }
}

#[cfg(test)]
mod test_rename_option_normalization {
    use std::path::PathBuf;

    use clap::Parser;
    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use cli_tools_qtorrent::torrent::{Info, Torrent};

    use crate::config::QtorrentConfig;

    use super::*;

    fn write_torrent_with_internal_name(dir: &Path, filename: &str, internal_name: &str) -> PathBuf {
        let mut torrent = Torrent::default();
        torrent.announce = Some("http://tracker.example.com/announce".to_string());
        torrent.info = Info {
            name: Some(internal_name.to_string()),
            length: Some(1_000_000),
            piece_length: 262_144,
            pieces: ByteBuf::from(vec![0_u8; 20]),
            ..Info::default()
        };
        let path = dir.join(filename);
        std::fs::write(&path, serde_bencode::to_bytes(&torrent).expect("serialize")).expect("write");
        path
    }

    fn qtorrent_with_args(arguments: &[&str]) -> QTorrent {
        let args = QtorrentArgs::try_parse_from(arguments).expect("parse args");
        QTorrent::from_config(
            Config::from_args_with_user_config(args, QtorrentConfig::default()),
            None,
        )
    }

    #[test]
    fn yes_auto_rename_and_dryrun_preserve_internal_date_and_extension() -> Result<()> {
        let temp = TempDir::new()?;
        let torrent_path = write_torrent_with_internal_name(temp.path(), "Friendly.torrent", "Internal.2024.01.15.mp4");
        let root = temp.path().to_string_lossy().into_owned();
        let application = qtorrent_with_args(&["qtorrent", &root, "--yes", "--auto-rename", "--dryrun"]);
        let torrents = application.parse_torrents(&[torrent_path]);

        let auto_name = application.prompt_rename(&torrents[0])?;
        let preview = application.preview_torrents(torrents);

        assert_eq!(auto_name.as_deref(), Some("Friendly.2024.01.15.mp4"));
        assert_eq!(preview[0].rename_to.as_deref(), Some("Friendly.2024.01.15.mp4"));
        Ok(())
    }
}

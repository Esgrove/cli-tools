//! Launcher for the `filefind web` local dashboard subcommand.
//!
//! Probes for an already running dashboard (such as one embedded in `filefindd`),
//! or starts `filefind-web` backed by either live daemon IPC or a direct `filefind.redb` snapshot.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use cli_tools_common::{print_cyan, print_green, print_yellow};
use filefind_common::config::UserConfig;
use filefind_common::{CONFIG_PATH_ENV, DATABASE_PATH_ENV, IPC_QUERY_TIMEOUT, IpcClient};
use filefind_web::{
    InProcessSource, IpcSource, WebDataSource, WebServerOptions, check_existing_server, format_host_port_url,
    open_in_browser, run_web_server,
};

/// Environment variable overriding the IPC socket or named pipe path.
const IPC_PATH_ENV: &str = "FILEFIND_IPC_PATH";

/// CLI overrides for the `filefind web` subcommand.
#[derive(Debug, Clone)]
pub struct WebLaunchArgs {
    /// Optional bind interface override (`-H/--host`).
    pub host: Option<String>,
    /// Optional bind port override (`-p/--port`).
    pub port: Option<u16>,
    /// Skip opening the default web browser (`-n/--no-open`).
    pub no_open: bool,
    /// Disable destructive file endpoints (`-R/--read-only`).
    pub read_only: bool,
}

/// Start or attach to the local `filefind` web dashboard.
///
/// # Errors
/// Returns an error if the database cannot be opened or the HTTP server fails to bind.
pub fn run_web(user_config: &UserConfig, database_path: PathBuf, args: &WebLaunchArgs) -> Result<()> {
    let mut options = WebServerOptions::from_config(&user_config.web, user_config.daemon.path_mappings.clone());
    if let Some(ref host) = args.host {
        options.host.clone_from(host);
    }
    if let Some(port) = args.port {
        options.port = port;
    }
    if args.read_only {
        options.allow_mutations = false;
    }

    if options.port != 0 && check_existing_server(&options.host, options.port) {
        let url = format_host_port_url(&options.host, options.port);
        print_green!("Filefind web dashboard is already running at {url}");
        if !args.no_open
            && let Err(error) = open_in_browser(&url)
        {
            print_yellow!("Could not open browser automatically: {error}");
        }
        return Ok(());
    }

    let (source, mode_label) = build_data_source(database_path)?;
    let no_open = args.no_open;
    let read_only = !options.allow_mutations;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to create async runtime for web server")?;

    runtime.block_on(run_web_server(
        Arc::new(source),
        options,
        move |url| {
            print_green!("Filefind web dashboard listening at {url} ({mode_label})");
            if read_only {
                print_cyan!("Read-only mode active: file move and trash endpoints are disabled");
            }
            print_cyan!("Press Ctrl+C to stop");
            if !no_open && let Err(error) = open_in_browser(url) {
                print_yellow!("Could not open browser automatically: {error}");
            }
        },
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    ))
}

/// Select IPC mode when `filefindd` is reachable (and not bypassed by isolated test env vars),
/// falling back to a direct offline `filefind.redb` snapshot otherwise.
fn build_data_source(database_path: PathBuf) -> Result<(WebDataSource, &'static str)> {
    let should_try_ipc = std::env::var_os(IPC_PATH_ENV).is_some()
        || (std::env::var_os(DATABASE_PATH_ENV).is_none() && std::env::var_os(CONFIG_PATH_ENV).is_none());

    if should_try_ipc && IpcClient::with_timeout(IPC_QUERY_TIMEOUT).is_daemon_running() {
        let custom_ipc_path = std::env::var_os(IPC_PATH_ENV).map(PathBuf::from);
        return Ok((
            WebDataSource::Ipc(IpcSource::new(database_path, custom_ipc_path)),
            "connected to filefindd via IPC",
        ));
    }

    let offline = InProcessSource::open_offline(database_path)?;
    Ok((WebDataSource::InProcess(offline), "offline database mode"))
}

//! Launcher for the `filefind web` local dashboard subcommand.
//!
//! Probes for an already running dashboard (such as one embedded in `filefindd`),
//! or starts `filefind-web` backed by either live daemon IPC or a direct `filefind.redb` snapshot.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use cli_tools_common::{open_url, print_cyan, print_green, print_yellow};
use filefind_common::config::{UserConfig, WebConfig};
use filefind_common::{
    CONFIG_PATH_ENV, DATABASE_PATH_ENV, IPC_QUERY_TIMEOUT, IndexScope, IpcClient, database_identity,
};
use filefind_web::{
    InProcessSource, IpcSource, ReuseDecision, WebDataSource, WebServerOptions, evaluate_server_reuse,
    format_host_port_url, probe_existing_server, run_web_server, shutdown_signal,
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

    let open_browser = opens_browser(&user_config.web, args);
    let daemon_is_live = is_live_daemon_reachable();
    let expected_database_id = database_identity(&database_path);

    if options.port != 0 {
        let url = format_host_port_url(&options.host, options.port);
        let probe = probe_existing_server(&options.host, options.port);
        match evaluate_server_reuse(
            probe,
            &expected_database_id,
            options.allow_mutations,
            daemon_is_live,
            &url,
        ) {
            ReuseDecision::ReuseExisting(_) => {
                print_green!("Filefind web dashboard is already running at {url}");
                if open_browser && let Err(error) = open_url(&url) {
                    print_yellow!("Could not open browser automatically: {error}");
                }
                return Ok(());
            }
            ReuseDecision::Incompatible { reason, advice } => bail!("{reason}; {advice}"),
            ReuseDecision::StartNew => {}
        }
    }

    let (source, mode_label) = build_data_source(
        database_path,
        IndexScope::from_daemon_config(&user_config.daemon),
        daemon_is_live,
    )?;
    let read_only = !options.allow_mutations;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to create async runtime for web server")?;

    runtime.block_on(async {
        let shutdown = shutdown_signal()?;
        run_web_server(
            Arc::new(source),
            options,
            move |url| {
                print_green!("Filefind web dashboard listening at {url} ({mode_label})");
                if read_only {
                    print_cyan!("Read-only mode active: file move and trash endpoints are disabled");
                }
                print_cyan!("Press Ctrl+C to stop");
                if open_browser && let Err(error) = open_url(url) {
                    print_yellow!("Could not open browser automatically: {error}");
                }
            },
            shutdown,
        )
        .await
    })
}

/// Return whether the launch opens the dashboard in the browser, which both the config and the arguments can turn off.
const fn opens_browser(config: &WebConfig, args: &WebLaunchArgs) -> bool {
    config.open_browser && !args.no_open
}

/// Return whether a live `filefindd` daemon is reachable via IPC for this CLI invocation.
fn is_live_daemon_reachable() -> bool {
    let custom_ipc_path = std::env::var_os(IPC_PATH_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let should_try_ipc = custom_ipc_path.is_some()
        || (std::env::var_os(DATABASE_PATH_ENV).is_none() && std::env::var_os(CONFIG_PATH_ENV).is_none());
    if !should_try_ipc {
        return false;
    }

    let mut client = IpcClient::with_timeout(IPC_QUERY_TIMEOUT);
    if let Some(socket_path) = custom_ipc_path {
        client = client.with_pipe_path(socket_path);
    }
    client.is_daemon_running()
}

/// Select IPC mode when `filefindd` is reachable (and not bypassed by isolated test env vars),
/// falling back to a direct offline `filefind.redb` snapshot otherwise.
fn build_data_source(
    database_path: PathBuf,
    scope: IndexScope,
    daemon_is_live: bool,
) -> Result<(WebDataSource, &'static str)> {
    if daemon_is_live {
        let custom_ipc_path = std::env::var_os(IPC_PATH_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        return Ok((
            WebDataSource::Ipc(IpcSource::new(database_path, custom_ipc_path)),
            "connected to filefindd via IPC",
        ));
    }

    let offline = InProcessSource::open_offline_with_scope(database_path, scope)?;
    Ok((WebDataSource::InProcess(offline), "offline database mode"))
}

#[cfg(test)]
mod test_launch_plan {
    use super::*;

    #[test]
    fn browser_opens_only_when_the_config_and_the_arguments_allow_it() {
        for (open_browser, no_open, expected) in [
            (true, false, true),
            (true, true, false),
            (false, false, false),
            (false, true, false),
        ] {
            let config = WebConfig {
                open_browser,
                ..WebConfig::default()
            };
            let args = WebLaunchArgs {
                host: None,
                port: None,
                no_open,
                read_only: false,
            };
            assert_eq!(opens_browser(&config, &args), expected, "{open_browser} {no_open}");
        }
    }
}

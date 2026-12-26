//! Window with the job queue of `filemove`.
//!
//! The process owns the queue of the user. A second launch hands its request to the first one and ends, see [`launch`].
//! Messages go to `~/logs/filemove/filemove-gui.<date>.log`, since a window program has no terminal.

#![cfg_attr(windows, windows_subsystem = "windows")]

// The Action derive generates `gpui::` paths, which resolve through the kit under this name.
extern crate gpui_kit as gpui;

mod app;
mod closing;
mod conflict_panel;
mod control_ids;
#[cfg(windows)]
mod explorer_settings;
mod file_table;
mod job_controls;
mod job_list;
mod job_order;
mod job_row;
mod launch;
mod overall;
mod selection;
mod session;
mod settings_store;
mod settings_window;
#[cfg(feature = "snapshot")]
mod snapshot;
mod speed_graph;
mod taskbar;
#[cfg(test)]
mod test_helpers;
mod theme;
mod window_state;
#[cfg(test)]
mod window_tests;

use std::cell::Cell;
use std::rc::Rc;

use anyhow::{Context as _, Result};
use clap::{CommandFactory as _, Parser, Subcommand};
use clap_complete::Shell;
use cli_tools_common::generate_shell_completion;
use cli_tools_filemove::host::queue_path;
use gpui_kit::{
    App, AppContext as _, Bounds, Entity, Render, TitlebarOptions, Window, WindowBounds, WindowOptions, px, size,
};
use tracing_appender::rolling::{RollingFileAppender, Rotation};

use crate::app::{APP_TITLE, AppView, StartError};
use crate::closing::{WindowActions, handle_closing};
use crate::launch::{LaunchCommand, LaunchRequest, show_error};
use crate::session::Session;
use crate::window_state::WindowState;

/// Size of the window when nothing was saved.
const DEFAULT_WINDOW_SIZE: (f32, f32) = (900.0, 560.0);

/// Smallest size of the window.
const MINIMUM_WINDOW_SIZE: (f32, f32) = (560.0, 240.0);

/// Number of days for which log files are kept.
const LOG_FILE_COUNT: usize = 14;

/// Command line arguments of the window.
#[derive(Parser)]
#[command(author, version = cli_tools_version::VERSION_INFO, name = env!("CARGO_BIN_NAME"), about)]
struct Args {
    #[command(subcommand)]
    command: Option<GuiCommand>,
}

/// What to do besides opening the window.
#[derive(Subcommand)]
enum GuiCommand {
    #[command(flatten)]
    Launch(LaunchCommand),

    /// Generate shell completion script
    #[command(name = "completion")]
    Completion {
        /// Shell to generate completion for
        #[arg(value_enum)]
        shell: Shell,

        /// Install completion script to the shell's completion directory
        #[arg(short = 'I', long)]
        install: bool,

        /// Print where the script is installed
        #[arg(short, long)]
        verbose: bool,
    },
}

/// Open the window, unless the arguments ask for something else.
fn main() -> Result<()> {
    let command = match Args::parse().command {
        Some(GuiCommand::Completion {
            shell,
            install,
            verbose,
        }) => return generate_shell_completion(shell, Args::command(), install, verbose, env!("CARGO_BIN_NAME")),
        Some(GuiCommand::Launch(command)) => Some(command),
        None => None,
    };
    init_logging()?;
    let claimed = LaunchRequest::new(command).and_then(|request| Ok((request.claim_queue(&queue_path())?, request)));
    let session = match claimed {
        Ok((Some(host), request)) => Session::start(host, request).inspect_err(|error| tracing::error!("{error:#}")),
        Ok((None, _)) => return Ok(()),
        Err(error) => {
            show_error(&error);
            return Err(error);
        }
    };
    tracing::info!("{}", cli_tools_version::VERSION_INFO);
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        theme::install(cx);
        match session {
            Ok(session) => open_main_window(session, cx),
            Err(error) => open_window(cx, move |window, cx| cx.new(|cx| StartError::new(&error, window, cx))),
        }
    });
    Ok(())
}

/// Open the window of the queue, and end the transfers with the app.
fn open_main_window(session: Session, cx: &mut App) {
    let queue = session.queue.clone();
    cx.on_app_quit(move |_| {
        session::stop(&queue);
        std::future::ready(())
    })
    .detach();
    let state = Rc::new(Cell::new(None));
    let last_state = Rc::clone(&state);
    cx.on_app_quit(move |_| {
        if let Some(Err(error)) = last_state.get().map(|state: WindowState| state.save()) {
            tracing::warn!("Failed to save the place of the window: {error:#}");
        }
        std::future::ready(())
    })
    .detach();
    open_window(cx, |window, cx| {
        let view = cx.new(|cx| {
            cx.observe_window_bounds(window, move |_, window, _| {
                state.set(Some(window.window_bounds().into()));
            })
            .detach();
            AppView::new(session, WindowActions::default(), window, cx)
        });
        handle_closing(&view, window, cx);
        view
    });
}

/// Open the main window with this content. The app ends with it.
fn open_window<V: Render>(cx: &mut App, build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static) {
    let default_size = size(px(DEFAULT_WINDOW_SIZE.0), px(DEFAULT_WINDOW_SIZE.1));
    let options = WindowOptions {
        window_bounds: Some(
            WindowState::load()
                .and_then(|state| state.visible_bounds(cx))
                .unwrap_or_else(|| WindowBounds::Windowed(Bounds::centered(None, default_size, cx))),
        ),
        window_min_size: Some(size(px(MINIMUM_WINDOW_SIZE.0), px(MINIMUM_WINDOW_SIZE.1))),
        titlebar: Some(TitlebarOptions {
            title: Some(APP_TITLE.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opening = gpui_kit::open_window(options, cx, build);
    cx.spawn(async move |cx| match opening.await {
        Ok((window, _)) => cx.update(|cx| {
            #[cfg(feature = "snapshot")]
            snapshot::schedule(window, cx);
            let main_window = window.window_id();
            cx.on_window_closed(move |cx, closed| {
                if closed == main_window {
                    cx.quit();
                }
            })
            .detach();
        }),
        Err(error) => {
            tracing::error!("Failed to open the window: {error:#}");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
    cx.activate(true);
}

/// Write the log messages to a file per day.
fn init_logging() -> Result<()> {
    let directory = dirs::home_dir()
        .context("Failed to find the home directory")?
        .join("logs/filemove");
    let writer = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(env!("CARGO_BIN_NAME"))
        .filename_suffix("log")
        .max_log_files(LOG_FILE_COUNT)
        .build(directory)
        .context("Failed to create the log file")?;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(writer)
        .init();
    Ok(())
}

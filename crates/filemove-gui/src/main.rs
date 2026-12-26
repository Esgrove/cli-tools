//! Window with the job queue of `filemove`.
//!
//! The arguments only cover the version and the shell completions.
//! Messages go to `~/logs/filemove/filemove-gui.<date>.log`, since a window program has no terminal.

#![cfg_attr(windows, windows_subsystem = "windows")]

// The Action derive generates `gpui::` paths, which resolve through the kit under this name.
extern crate gpui_kit as gpui;

mod app;
mod theme;

use anyhow::{Context as _, Result};
use clap::{CommandFactory as _, Parser, Subcommand};
use clap_complete::Shell;
use cli_tools_common::generate_shell_completion;
use gpui_kit::{App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use tracing_appender::rolling::{RollingFileAppender, Rotation};

use crate::app::{APP_TITLE, AppView};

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

/// What to do instead of opening the window.
#[derive(Subcommand)]
enum GuiCommand {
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
    if let Some(GuiCommand::Completion {
        shell,
        install,
        verbose,
    }) = Args::parse().command
    {
        return generate_shell_completion(shell, Args::command(), install, verbose, env!("CARGO_BIN_NAME"));
    }
    init_logging()?;
    tracing::info!("{}", cli_tools_version::VERSION_INFO);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(open_main_window);
    Ok(())
}

/// Prepare the app and open its window. The app ends with the window.
fn open_main_window(cx: &mut App) {
    gpui_kit::init(cx);
    theme::install(cx);
    let default_size = size(px(DEFAULT_WINDOW_SIZE.0), px(DEFAULT_WINDOW_SIZE.1));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, default_size, cx))),
        window_min_size: Some(size(px(MINIMUM_WINDOW_SIZE.0), px(MINIMUM_WINDOW_SIZE.1))),
        titlebar: Some(TitlebarOptions {
            title: Some(APP_TITLE.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opening = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| AppView::new(window, cx)));
    cx.spawn(async move |cx| {
        if let Err(error) = opening.await {
            tracing::error!("Failed to open the window: {error:#}");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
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

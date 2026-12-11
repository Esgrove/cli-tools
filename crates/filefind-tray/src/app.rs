//! Main application logic for the system tray.
//!
//! This module handles the tray icon, menu creation, background IPC worker,
//! and platform-native event loops for the filefind tray application.

#[cfg(windows)]
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(target_os = "macos")]
use objc2::MainThreadMarker;
#[cfg(target_os = "macos")]
use objc2::rc::autoreleasepool;
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
use serde::Deserialize;
use tracing::{error, info, trace, warn};
use tray_icon::menu::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};
#[cfg(windows)]
use windows_sys::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, SW_HIDE, SW_SHOWNORMAL, TranslateMessage, WM_QUIT,
};

use cli_tools_common::format_number;
use filefind_common::config::UserConfig;
use filefind_common::{DaemonStateInfo, DaemonStatus, IPC_QUERY_TIMEOUT, IpcClient, database_identity};

use crate::icons;

/// Menu item identifiers.
mod menu_ids {
    pub const STATUS: &str = "status";
    pub const START: &str = "start";
    pub const STOP: &str = "stop";
    pub const RESCAN: &str = "rescan";
    pub const OPEN_WEB: &str = "open_web";
    pub const QUIT: &str = "quit";
}

/// Highest value `ShellExecuteW` returns for a failure. Any greater value means success.
#[cfg(windows)]
const SHELL_EXECUTE_ERROR_LIMIT: usize = 32;

/// Timeout for probing whether `filefind-web` is already listening before spawning `filefind web`.
const WEB_HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// Polling interval for daemon status checks on the background worker thread.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);

/// Short delay after issuing Start or Stop before polling status again.
const WAIT_INTERVAL: Duration = Duration::from_millis(500);

/// Event loop pump slice so menu and status updates stay responsive without busy-spinning.
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Longest time quitting waits for the worker thread to stop the web process and end.
const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Delay between the checks for the worker thread having ended.
const WORKER_STOP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Holds references to menu items that need dynamic state updates.
struct MenuItems {
    status: MenuItem,
    start: MenuItem,
    stop: MenuItem,
    rescan: MenuItem,
}

/// Enabled flags for the three interactive daemon control menu items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MenuEnabledStates {
    /// Whether "Start daemon" is enabled.
    start: bool,
    /// Whether "Stop daemon" is enabled.
    stop: bool,
    /// Whether "Rescan" is enabled.
    rescan: bool,
}

/// Channels connecting the UI event loop to the background IPC worker thread.
struct IpcWorkerHandle {
    /// Sends Start, Stop, Rescan, and Shutdown commands to the worker thread.
    command_sender: Sender<WorkerCommand>,
    /// Receives daemon status snapshots polled by the worker thread.
    status_receiver: Receiver<DaemonStatus>,
    /// The worker thread, which stops the web process it started before it ends.
    thread: JoinHandle<()>,
}

/// Structured health payload parsed from `filefind-web`'s `GET /api/health` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct TrayWebHealth {
    /// Service marker (`"filefind-web"`).
    service: String,
    /// Health status (`"ok"`).
    status: String,
    /// Active backend data source slug (`embedded_daemon`, `daemon_ipc`, or `offline_database`).
    source: String,
    /// Whether file move and trash mutations are enabled on the running server.
    allow_mutations: bool,
    /// Canonical database identity string served by the running dashboard.
    database_id: Option<String>,
}

/// Commands sent from the UI event loop to the background IPC worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerCommand {
    /// Launch the daemon process.
    Start,
    /// Send a Stop IPC request to the running daemon.
    Stop,
    /// Send a Rescan IPC request to the running daemon.
    Rescan,
    /// Open or launch the local filefind web dashboard.
    OpenWeb,
    /// Shut down the background worker thread.
    Shutdown,
}

/// Result of probing a configured `filefind-web` host and port from the tray.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TrayWebProbe {
    /// No process accepted a connection on the target address.
    NotRunning,
    /// A `filefind-web` dashboard responded with structured capabilities.
    FilefindWeb(TrayWebHealth),
    /// Another listener occupies the port.
    OtherListener,
}

/// Reuse decision for opening the local web dashboard from the tray.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TrayWebReuse {
    /// Start a new `filefind web` process.
    SpawnNew,
    /// Reuse the already running compatible dashboard.
    ReuseExisting,
    /// Refuse to attach to an incompatible server or unrelated listener.
    Refuse(String),
}

impl IpcWorkerHandle {
    /// Ask the worker thread to stop and wait for it, so the web process it started is gone when the tray exits.
    ///
    /// The wait is bounded, since the worker can be in the middle of a daemon request when the user quits.
    fn shut_down(&self) {
        let _ = self.command_sender.send(WorkerCommand::Shutdown);
        let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
        while !self.thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(WORKER_STOP_POLL_INTERVAL);
        }
        if !self.thread.is_finished() {
            warn!("The tray worker did not stop in time, a web process it started may keep running");
        }
    }
}

/// Run the tray application on the platform-native event loop.
///
/// This function does not return under normal operation until the user selects Quit.
/// Quitting closes the tray application and the `filefind web` process it started,
/// and leaves any running daemon intact.
///
/// # Errors
/// Returns an error if the platform event loop, tray icon, or menu cannot be initialized.
pub fn run() -> Result<()> {
    info!("Starting tray application");

    #[cfg(target_os = "macos")]
    {
        run_macos()
    }

    #[cfg(windows)]
    {
        run_windows()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        run_gtk()
    }
}

/// Run the macOS menu-bar application on the main-thread `AppKit` event loop.
///
/// Initializes `NSApplication` with an accessory activation policy (no Dock icon)
/// and calls `finishLaunching` before creating the status item so fullscreen spaces
/// and `AppKit` menus behave correctly.
#[cfg(target_os = "macos")]
fn run_macos() -> Result<()> {
    let main_thread = MainThreadMarker::new().context("filefind-tray must run on the main thread")?;
    let application = NSApplication::sharedApplication(main_thread);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    application.finishLaunching();

    let (tray_icon, menu_items) = create_tray_icon()?;
    let worker = spawn_ipc_worker();
    let menu_channel = MenuEvent::receiver();
    let mut previous_state: Option<DaemonStateInfo> = None;
    let mut should_quit = false;

    while !should_quit {
        autoreleasepool(|_| {
            drain_status_updates(&worker.status_receiver, &tray_icon, &menu_items, &mut previous_state);
            if drain_menu_events(menu_channel, &worker.command_sender) {
                should_quit = true;
                return;
            }

            let until = NSDate::dateWithTimeIntervalSinceNow(EVENT_POLL_INTERVAL.as_secs_f64());
            // SAFETY: `NSDefaultRunLoopMode` is an immutable AppKit/Foundation constant on the main thread.
            #[expect(unsafe_code, reason = "reading the AppKit default run loop mode")]
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(event) =
                application.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true)
            {
                application.sendEvent(&event);
                application.updateWindows();
            }
        });
    }

    worker.shut_down();
    drop(tray_icon);
    Ok(())
}

/// Run the Windows system tray message pump.
#[cfg(windows)]
#[expect(unsafe_code, reason = "running the Win32 message loop")]
fn run_windows() -> Result<()> {
    let (tray_icon, menu_items) = create_tray_icon()?;
    let worker = spawn_ipc_worker();
    let menu_channel = MenuEvent::receiver();
    let mut previous_state: Option<DaemonStateInfo> = None;
    let mut should_quit = false;
    let mut msg: MSG = unsafe { std::mem::zeroed() };

    while !should_quit {
        drain_status_updates(&worker.status_receiver, &tray_icon, &menu_items, &mut previous_state);
        if drain_menu_events(menu_channel, &worker.command_sender) {
            should_quit = true;
            // SAFETY: PostQuitMessage is always safe to call on the UI thread.
            unsafe {
                PostQuitMessage(0);
            }
        }

        // SAFETY: PeekMessageW, TranslateMessage, and DispatchMessageW operate on a valid MSG struct.
        while unsafe { PeekMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                should_quit = true;
                break;
            }

            unsafe {
                TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
        }

        if !should_quit {
            std::thread::sleep(EVENT_POLL_INTERVAL);
        }
    }

    worker.shut_down();
    drop(tray_icon);
    Ok(())
}

/// Run the Linux/BSD AppIndicator tray application on the GTK event loop.
#[cfg(all(unix, not(target_os = "macos")))]
fn run_gtk() -> Result<()> {
    gtk::init().context("Failed to initialize GTK (is a graphical display session available?)")?;

    let (tray_icon, menu_items) = create_tray_icon()?;
    let worker = spawn_ipc_worker();
    let menu_channel = MenuEvent::receiver();
    let mut previous_state: Option<DaemonStateInfo> = None;
    let mut should_quit = false;

    while !should_quit {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }

        drain_status_updates(&worker.status_receiver, &tray_icon, &menu_items, &mut previous_state);
        if drain_menu_events(menu_channel, &worker.command_sender) {
            should_quit = true;
            break;
        }

        std::thread::sleep(EVENT_POLL_INTERVAL);
    }

    worker.shut_down();
    drop(tray_icon);
    Ok(())
}

/// Spawn a background worker thread that handles all synchronous IPC polling and daemon commands.
fn spawn_ipc_worker() -> IpcWorkerHandle {
    let (command_sender, command_receiver) = mpsc::channel::<WorkerCommand>();
    let (status_sender, status_receiver) = mpsc::channel::<DaemonStatus>();

    let thread = std::thread::Builder::new()
        .name("tray-ipc-worker".to_string())
        .spawn(move || {
            let mut web_process: Option<Child> = None;
            let ipc_client = IpcClient::new();
            info!("Checking initial daemon status...");
            if status_sender.send(get_daemon_status(&ipc_client)).is_err() {
                return;
            }

            loop {
                match command_receiver.recv_timeout(UPDATE_INTERVAL) {
                    Ok(WorkerCommand::Start) => {
                        info!("Starting daemon...");
                        if let Err(error) = start_daemon() {
                            error!("Failed to start daemon: {error:#}");
                        }
                        std::thread::sleep(WAIT_INTERVAL);
                        if status_sender.send(get_daemon_status(&ipc_client)).is_err() {
                            break;
                        }
                    }
                    Ok(WorkerCommand::Stop) => {
                        info!("Stopping daemon...");
                        match ipc_client.stop_daemon() {
                            Ok(()) => info!("Stop command sent successfully"),
                            Err(error) => error!("Failed to stop daemon: {error:#}"),
                        }
                        std::thread::sleep(WAIT_INTERVAL);
                        if status_sender.send(get_daemon_status(&ipc_client)).is_err() {
                            break;
                        }
                    }
                    Ok(WorkerCommand::Rescan) => {
                        info!("Triggering rescan...");
                        match ipc_client.rescan() {
                            Ok(()) => info!("Rescan command sent successfully"),
                            Err(error) => error!("Failed to trigger rescan: {error:#}"),
                        }
                        if status_sender.send(get_daemon_status(&ipc_client)).is_err() {
                            break;
                        }
                    }
                    Ok(WorkerCommand::OpenWeb) => {
                        info!("Opening Filefind Web UI...");
                        match open_web_ui() {
                            Ok(Some(started)) => {
                                // A healthy process from an earlier click would have been reused,
                                // so the one this replaces is not serving the dashboard and is stopped.
                                if let Some(mut replaced) = web_process.replace(started) {
                                    stop_web_process(&mut replaced);
                                }
                            }
                            Ok(None) => {}
                            Err(error) => error!("Failed to open Web UI: {error:#}"),
                        }
                    }
                    Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if status_sender.send(get_daemon_status(&ipc_client)).is_err() {
                            break;
                        }
                    }
                }
            }

            if let Some(mut started) = web_process {
                info!("Stopping the filefind web process the tray started");
                stop_web_process(&mut started);
            }
        })
        .expect("Failed to spawn tray IPC worker thread");

    IpcWorkerHandle {
        command_sender,
        status_receiver,
        thread,
    }
}

/// Drain pending daemon status snapshots from the worker and apply the latest one to the UI.
fn drain_status_updates(
    status_receiver: &Receiver<DaemonStatus>,
    tray_icon: &TrayIcon,
    menu_items: &MenuItems,
    previous_state: &mut Option<DaemonStateInfo>,
) {
    let mut latest = None;
    while let Ok(status) = status_receiver.try_recv() {
        latest = Some(status);
    }
    if let Some(status) = latest {
        *previous_state = Some(apply_tray_status(tray_icon, menu_items, &status, *previous_state));
    }
}

/// Drain pending menu events, dispatching daemon commands to the worker and returning true on Quit.
fn drain_menu_events(
    menu_channel: &tray_icon::menu::MenuEventReceiver,
    command_sender: &Sender<WorkerCommand>,
) -> bool {
    let mut quit_requested = false;
    while let Ok(event) = menu_channel.try_recv() {
        match event.id.0.as_str() {
            menu_ids::START => {
                let _ = command_sender.send(WorkerCommand::Start);
            }
            menu_ids::STOP => {
                let _ = command_sender.send(WorkerCommand::Stop);
            }
            menu_ids::RESCAN => {
                let _ = command_sender.send(WorkerCommand::Rescan);
            }
            menu_ids::OPEN_WEB => {
                let _ = command_sender.send(WorkerCommand::OpenWeb);
            }
            menu_ids::QUIT => {
                info!("Quitting tray application");
                quit_requested = true;
            }
            _ => {}
        }
    }
    quit_requested
}

/// Create the tray icon with menu.
fn create_tray_icon() -> Result<(TrayIcon, MenuItems)> {
    let icon = icons::create_stopped_icon()?;
    let (menu, menu_items) = create_menu()?;

    let tray_icon = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip("Filefind - Stopped")
        .with_menu(Box::new(menu))
        .build()
        .context("Failed to build tray icon")?;

    Ok((tray_icon, menu_items))
}

/// Create the tray menu.
///
/// Returns the menu and the menu items that need dynamic state updates.
fn create_menu() -> Result<(Menu, MenuItems)> {
    let menu = Menu::new();

    // Status item (disabled, shows current state)
    let status_item = MenuItem::with_id(menu_ids::STATUS, "Status: Unknown", false, None);

    // Control items (initial state: daemon assumed stopped)
    let start_item = MenuItem::with_id(menu_ids::START, "Start daemon", true, None);
    let stop_item = MenuItem::with_id(menu_ids::STOP, "Stop daemon", false, None);
    let rescan_item = MenuItem::with_id(menu_ids::RESCAN, "Rescan", false, None);
    let open_web_item = MenuItem::with_id(menu_ids::OPEN_WEB, "Open Web UI", true, None);

    // Quit item
    let quit_item = MenuItem::with_id(menu_ids::QUIT, "Quit", true, None);

    // About item
    let about_item = PredefinedMenuItem::about(Some("About Filefind"), Some(about_metadata()));

    // Build the menu
    menu.append(&status_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&open_web_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&start_item)?;
    menu.append(&stop_item)?;
    menu.append(&rescan_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&about_item)?;
    menu.append(&quit_item)?;

    let menu_items = MenuItems {
        status: status_item,
        start: start_item,
        stop: stop_item,
        rescan: rescan_item,
    };

    Ok((menu, menu_items))
}

/// Compute enabled states for the interactive daemon control menu items.
const fn menu_enabled_states(state: DaemonStateInfo) -> MenuEnabledStates {
    match state {
        DaemonStateInfo::Stopped => MenuEnabledStates {
            start: true,
            stop: false,
            rescan: false,
        },
        DaemonStateInfo::Running => MenuEnabledStates {
            start: false,
            stop: true,
            rescan: true,
        },
        DaemonStateInfo::Scanning => MenuEnabledStates {
            start: false,
            stop: true,
            rescan: false,
        },
        DaemonStateInfo::Starting | DaemonStateInfo::Stopping => MenuEnabledStates {
            start: false,
            stop: false,
            rescan: false,
        },
    }
}

/// Apply a daemon status snapshot to the tray icon, tooltip, and menu items on the UI thread.
fn apply_tray_status(
    tray_icon: &TrayIcon,
    menu_items: &MenuItems,
    status: &DaemonStatus,
    previous_state: Option<DaemonStateInfo>,
) -> DaemonStateInfo {
    let current_state = status.state;

    match previous_state {
        None => {
            info!(
                "Daemon status initialized: state={current_state:?}, files={}, directories={}",
                format_number(status.indexed_files),
                format_number(status.indexed_directories)
            );
        }
        Some(prev) if prev != current_state => {
            info!(
                "Daemon state changed: {prev:?} -> {current_state:?} (files: {}, directories: {})",
                format_number(status.indexed_files),
                format_number(status.indexed_directories)
            );
        }
        _ => {
            trace!(
                "Status update: {current_state:?}, files={}, directories={}",
                status.indexed_files, status.indexed_directories
            );
        }
    }

    let icon = match current_state {
        DaemonStateInfo::Running => icons::create_running_icon(),
        DaemonStateInfo::Scanning => icons::create_scanning_icon(),
        DaemonStateInfo::Starting | DaemonStateInfo::Stopping => icons::create_default_icon(),
        DaemonStateInfo::Stopped => icons::create_stopped_icon(),
    };

    if let Ok(icon) = icon {
        let _ = tray_icon.set_icon(Some(icon));
    }

    let tooltip = format_status_tooltip(status);
    let _ = tray_icon.set_tooltip(Some(tooltip));

    let status_text = format_status_menu_text(status);
    menu_items.status.set_text(status_text);

    let enabled = menu_enabled_states(current_state);
    menu_items.start.set_enabled(enabled.start);
    menu_items.stop.set_enabled(enabled.stop);
    menu_items.rescan.set_enabled(enabled.rescan);

    current_state
}

/// Format the status for the menu item.
fn format_status_menu_text(status: &DaemonStatus) -> String {
    match status.state {
        DaemonStateInfo::Running => format!("Status: Running ({} files)", format_number(status.indexed_files)),
        DaemonStateInfo::Scanning => format!("Status: Scanning ({} files)", format_number(status.indexed_files)),
        DaemonStateInfo::Starting => "Status: Starting...".to_string(),
        DaemonStateInfo::Stopping => "Status: Stopping...".to_string(),
        DaemonStateInfo::Stopped => "Status: Stopped".to_string(),
    }
}

/// Get the current daemon status.
fn get_daemon_status(ipc_client: &IpcClient) -> DaemonStatus {
    match ipc_client.get_status() {
        Ok(status) => {
            trace!("Daemon status: {:?}", status.state);
            status
        }
        Err(error) => {
            warn!("Failed to get daemon status: {}", error);
            DaemonStatus::default()
        }
    }
}

/// Format the status for the tooltip.
fn format_status_tooltip(status: &DaemonStatus) -> String {
    match status.state {
        DaemonStateInfo::Running => {
            format!(
                "Filefind - Running\nFiles: {}\nDirectories: {}",
                format_number(status.indexed_files),
                format_number(status.indexed_directories)
            )
        }
        DaemonStateInfo::Scanning => {
            format!("Filefind - Scanning...\nFiles: {}", format_number(status.indexed_files))
        }
        DaemonStateInfo::Starting => "Filefind - Starting...".to_string(),
        DaemonStateInfo::Stopping => "Filefind - Stopping...".to_string(),
        DaemonStateInfo::Stopped => "Filefind - Stopped".to_string(),
    }
}

/// Resolve the sibling `filefindd` binary next to `current_exe`, falling back to `PATH`.
fn resolve_daemon_executable(current_exe: Option<&Path>) -> PathBuf {
    resolve_sibling_executable(current_exe, "filefindd")
}

/// Resolve the sibling `filefind` CLI binary next to `current_exe`, falling back to `PATH`.
fn resolve_cli_executable(current_exe: Option<&Path>) -> PathBuf {
    resolve_sibling_executable(current_exe, "filefind")
}

/// Resolve a sibling binary next to `current_exe`, falling back to looking it up on `PATH`.
fn resolve_sibling_executable(current_exe: Option<&Path>, base_name: &str) -> PathBuf {
    let binary_name = if cfg!(windows) {
        format!("{base_name}.exe")
    } else {
        base_name.to_string()
    };
    if let Some(exe) = current_exe {
        let sibling = exe.with_file_name(&binary_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(binary_name)
}

/// Open the local `filefind` web dashboard, reusing a compatible running server or spawning `filefind web`.
///
/// Returns the `filefind web` process when one was spawned, so the caller can stop it when the tray quits.
/// The process has no console and no window, so nothing else would ever stop it.
fn open_web_ui() -> Result<Option<Child>> {
    let user_config = UserConfig::load();
    let host = user_config.web.host.trim();
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let port = user_config.web.port;
    let url = format_web_url(host, port);
    let expected_database_id = database_identity(&user_config.database_path());
    let daemon_is_live = IpcClient::with_timeout(IPC_QUERY_TIMEOUT).is_daemon_running();

    if port != 0 {
        let probe = probe_web_health(host, port);
        match evaluate_tray_web_reuse(
            probe,
            &expected_database_id,
            user_config.web.allow_mutations,
            daemon_is_live,
            &url,
        ) {
            TrayWebReuse::ReuseExisting => {
                info!("Reusing running filefind web dashboard at {url}");
                open_url_in_browser(&url)?;
                return Ok(None);
            }
            TrayWebReuse::Refuse(reason) => bail!("{reason}"),
            TrayWebReuse::SpawnNew => {}
        }
    }

    let current_exe = std::env::current_exe().ok();
    let cli_path = resolve_cli_executable(current_exe.as_deref());
    info!("Spawning {} web to serve dashboard at {url}", cli_path.display());

    let mut command = Command::new(&cli_path);
    command
        .arg("web")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !user_config.web.allow_mutations {
        command.arg("--read-only");
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    let web_process = command
        .spawn()
        .with_context(|| format!("Failed to spawn {} web", cli_path.display()))?;
    Ok(Some(web_process))
}

/// Stop a `filefind web` process the tray started and wait until it is gone.
///
/// A process that already exited is only reaped.
fn stop_web_process(web_process: &mut Child) {
    if let Err(error) = web_process.kill() {
        warn!("Failed to stop the filefind web process: {error}");
    }
    if let Err(error) = web_process.wait() {
        warn!("Failed to wait for the filefind web process: {error}");
    }
}

/// Format an `http://host:port` URL, bracketing IPv6 literals.
fn format_web_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// Format a `host:port` HTTP `Host` header value, bracketing IPv6 literals.
fn format_web_host_header(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Probe `http://<host>:<port>/api/health` and parse structured `filefind-web` capabilities.
fn probe_web_health(host: &str, port: u16) -> TrayWebProbe {
    if port == 0 {
        return TrayWebProbe::NotRunning;
    }
    let connect_host = host.trim().trim_start_matches('[').trim_end_matches(']');
    let Ok(addrs) = (connect_host, port).to_socket_addrs() else {
        return TrayWebProbe::NotRunning;
    };

    let mut connected_stream = None;
    for addr in addrs {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, WEB_HEALTH_PROBE_TIMEOUT) {
            connected_stream = Some(stream);
            break;
        }
    }
    let Some(mut stream) = connected_stream else {
        return TrayWebProbe::NotRunning;
    };

    let _ = stream.set_read_timeout(Some(WEB_HEALTH_PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WEB_HEALTH_PROBE_TIMEOUT));
    let host_header = format_web_host_header(host, port);
    let request = format!("GET /api/health HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return TrayWebProbe::OtherListener;
    }

    let mut buffer = [0u8; 2048];
    let mut received = Vec::new();
    while received.len() < 16 * 1024 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(bytes_read) => {
                if let Some(chunk) = buffer.get(..bytes_read) {
                    received.extend_from_slice(chunk);
                }
            }
        }
    }

    let Ok(text) = std::str::from_utf8(&received) else {
        return TrayWebProbe::OtherListener;
    };
    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
        return TrayWebProbe::OtherListener;
    };
    let Some(status_line) = headers.lines().next() else {
        return TrayWebProbe::OtherListener;
    };
    if !status_line.starts_with("HTTP/1.1 200") && !status_line.starts_with("HTTP/1.0 200") {
        return TrayWebProbe::OtherListener;
    }

    match serde_json::from_str::<TrayWebHealth>(body.trim()) {
        Ok(health) if health.service == "filefind-web" && health.status == "ok" => TrayWebProbe::FilefindWeb(health),
        _ => TrayWebProbe::OtherListener,
    }
}

/// Evaluate whether an existing listener on `url` is safe for the tray to open.
fn evaluate_tray_web_reuse(
    probe: TrayWebProbe,
    expected_database_id: &str,
    desired_allow_mutations: bool,
    daemon_is_live: bool,
    url: &str,
) -> TrayWebReuse {
    match probe {
        TrayWebProbe::NotRunning => TrayWebReuse::SpawnNew,
        TrayWebProbe::OtherListener => TrayWebReuse::Refuse(format!(
            "Another listener is already bound at {url} and is not a filefind-web dashboard"
        )),
        TrayWebProbe::FilefindWeb(health) => {
            if health.database_id.as_deref() != Some(expected_database_id) {
                return TrayWebReuse::Refuse(format!(
                    "The filefind-web server at {url} serves a different index database"
                ));
            }
            if !desired_allow_mutations && health.allow_mutations {
                return TrayWebReuse::Refuse(format!(
                    "Refusing to attach read-only tray config to write-enabled filefind-web server at {url}"
                ));
            }
            if desired_allow_mutations && !health.allow_mutations {
                return TrayWebReuse::Refuse(format!(
                    "The filefind-web server at {url} is read-only while tray config expects mutations enabled"
                ));
            }
            if daemon_is_live && health.source == "offline_database" {
                return TrayWebReuse::Refuse(format!(
                    "The filefind-web server at {url} is serving an offline snapshot while filefindd is live"
                ));
            }
            TrayWebReuse::ReuseExisting
        }
    }
}

/// Open `url` in the system's default browser without inheriting stdio.
fn open_url_in_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to open browser for {url}"))?;
        Ok(())
    }

    // The shell opens the URL itself.
    // Going through `cmd` would flash a console window, since the tray has none, and would read "&" as its own.
    #[cfg(windows)]
    {
        let verb = to_wide(OsStr::new("open"));
        let target = to_wide(OsStr::new(url));
        // SAFETY: `ShellExecuteW` is a standard Windows API call.
        // Both strings are null-terminated UTF-16 buffers that outlive the call, and the unused ones are null.
        #[expect(unsafe_code, reason = "opening a URL through the Win32 shell API")]
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if (result as usize) <= SHELL_EXECUTE_ERROR_LIMIT {
            bail!("Failed to open browser for {url}: ShellExecuteW failed with code {result:?}");
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to open browser for {url}"))?;
        Ok(())
    }
}

/// Start the daemon process with elevated privileges on Windows.
///
/// Uses `ShellExecuteW` with the `runas` verb to request UAC elevation
/// so the daemon has administrator rights for MFT and USN Journal access.
/// The daemon is started with `filefindd start` so it spawns detached without a console window.
#[cfg(windows)]
fn start_daemon() -> Result<()> {
    let current_exe = std::env::current_exe().context("Failed to get current executable path")?;
    let exe_path = resolve_daemon_executable(Some(&current_exe));

    let verb = to_wide(OsStr::new("runas"));
    let file = to_wide(exe_path.as_os_str());
    let params = to_wide(OsStr::new("start"));

    // SAFETY: `ShellExecuteW` is a standard Windows API call.
    // All string pointers are valid null-terminated UTF-16 buffers that outlive the call.
    #[expect(unsafe_code, reason = "opening a path through the Win32 shell API")]
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_HIDE,
        )
    };

    if (result as usize) <= SHELL_EXECUTE_ERROR_LIMIT {
        anyhow::bail!("ShellExecuteW failed with code {result:?}, UAC prompt may have been declined");
    }

    Ok(())
}

/// Encode an `OsStr` as a null-terminated UTF-16 vector for Windows API calls.
#[cfg(windows)]
fn to_wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// Start the daemon process on Unix using the sibling `filefindd` binary when present.
#[cfg(not(windows))]
fn start_daemon() -> Result<()> {
    let current_exe = std::env::current_exe().ok();
    let daemon_path = resolve_daemon_executable(current_exe.as_deref());
    run_daemon_launcher(&daemon_path)
}

/// Run the Unix `filefindd start` launcher and wait for it to exit so no zombie child remains.
///
/// Captures the launcher's output and returns an error including its exit status and output
/// when launching fails.
#[cfg(not(windows))]
fn run_daemon_launcher(daemon_path: &Path) -> Result<()> {
    let output = Command::new(daemon_path)
        .arg("start")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Failed to start daemon process {}", daemon_path.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let details = stderr.trim();
        if details.is_empty() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stdout_details = stdout.trim();
            if stdout_details.is_empty() {
                anyhow::bail!(
                    "Daemon launcher {} exited with status {}",
                    daemon_path.display(),
                    output.status
                );
            }
            anyhow::bail!(
                "Daemon launcher {} exited with status {}: {stdout_details}",
                daemon_path.display(),
                output.status
            );
        }
        anyhow::bail!(
            "Daemon launcher {} exited with status {}: {details}",
            daemon_path.display(),
            output.status
        );
    }

    Ok(())
}

/// Application metadata for the About window.
///
/// Shows the multi-line build details with the version, git commit and branch, build time, and rustc version.
/// Windows and GTK show them under the description in `comments`,
/// and macOS shows them as `credits` since its About panel does not support `comments`.
fn about_metadata() -> AboutMetadata {
    let build_details = cli_tools_version::build_details();
    AboutMetadata {
        name: Some("Filefind".to_string()),
        version: Some(cli_tools_version::PACKAGE_VERSION.to_string()),
        authors: Some(vec!["Esgrove".to_string()]),
        comments: Some(format!("Fast file indexing and search\n\n{build_details}")),
        copyright: Some("MIT License".to_string()),
        license: Some("MIT".to_string()),
        website: Some("https://github.com/Esgrove/cli-tools".to_string()),
        website_label: Some("GitHub".to_string()),
        credits: Some(build_details),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_number() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_number(1_000_000_000), "1,000,000,000");
    }

    #[test]
    fn test_format_status_tooltip_stopped() {
        let status = DaemonStatus::default();
        let tooltip = format_status_tooltip(&status);
        assert!(tooltip.contains("Stopped"));
    }

    #[test]
    fn test_format_status_tooltip_running() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Running,
            indexed_files: 12345,
            indexed_directories: 678,
            ..Default::default()
        };
        let tooltip = format_status_tooltip(&status);
        assert!(tooltip.contains("Running"));
        assert!(tooltip.contains("12,345"));
        assert!(tooltip.contains("678"));
    }

    #[test]
    fn test_format_status_tooltip_scanning() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Scanning,
            indexed_files: 5000,
            ..Default::default()
        };
        let tooltip = format_status_tooltip(&status);
        assert!(tooltip.contains("Scanning"));
        assert!(tooltip.contains("5,000"));
    }

    #[test]
    fn test_format_status_menu_text_stopped() {
        let status = DaemonStatus::default();
        let text = format_status_menu_text(&status);
        assert_eq!(text, "Status: Stopped");
    }

    #[test]
    fn test_format_status_menu_text_running() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Running,
            indexed_files: 42_000,
            ..Default::default()
        };
        let text = format_status_menu_text(&status);
        assert!(text.starts_with("Status: Running"));
        assert!(text.contains("42,000"), "Should contain formatted file count");
    }

    #[test]
    fn test_format_status_menu_text_scanning() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Scanning,
            indexed_files: 1_234_567,
            ..Default::default()
        };
        let text = format_status_menu_text(&status);
        assert!(text.starts_with("Status: Scanning"));
        assert!(text.contains("1,234,567"), "Should contain formatted file count");
    }

    #[test]
    fn test_format_status_menu_text_starting() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Starting,
            ..Default::default()
        };
        let text = format_status_menu_text(&status);
        assert_eq!(text, "Status: Starting...");
    }

    #[test]
    fn test_format_status_menu_text_stopping() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Stopping,
            ..Default::default()
        };
        let text = format_status_menu_text(&status);
        assert_eq!(text, "Status: Stopping...");
    }

    #[test]
    fn test_format_status_menu_text_running_zero_files() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Running,
            indexed_files: 0,
            ..Default::default()
        };
        let text = format_status_menu_text(&status);
        assert!(text.starts_with("Status: Running"));
        assert!(text.contains("0 files"));
    }

    #[test]
    fn test_format_status_tooltip_starting() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Starting,
            ..Default::default()
        };
        let tooltip = format_status_tooltip(&status);
        assert_eq!(tooltip, "Filefind - Starting...");
    }

    #[test]
    fn test_format_status_tooltip_stopping() {
        let status = DaemonStatus {
            state: DaemonStateInfo::Stopping,
            ..Default::default()
        };
        let tooltip = format_status_tooltip(&status);
        assert_eq!(tooltip, "Filefind - Stopping...");
    }
}

#[cfg(test)]
mod test_tray_state_and_daemon_lookup {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn menu_enabled_states_match_every_daemon_lifecycle_state() {
        assert_eq!(
            menu_enabled_states(DaemonStateInfo::Stopped),
            MenuEnabledStates {
                start: true,
                stop: false,
                rescan: false,
            }
        );
        assert_eq!(
            menu_enabled_states(DaemonStateInfo::Starting),
            MenuEnabledStates {
                start: false,
                stop: false,
                rescan: false,
            }
        );
        assert_eq!(
            menu_enabled_states(DaemonStateInfo::Running),
            MenuEnabledStates {
                start: false,
                stop: true,
                rescan: true,
            }
        );
        assert_eq!(
            menu_enabled_states(DaemonStateInfo::Scanning),
            MenuEnabledStates {
                start: false,
                stop: true,
                rescan: false,
            }
        );
        assert_eq!(
            menu_enabled_states(DaemonStateInfo::Stopping),
            MenuEnabledStates {
                start: false,
                stop: false,
                rescan: false,
            }
        );
    }

    #[test]
    fn resolve_daemon_executable_prefers_sibling_binary_and_falls_back_to_path() {
        let temp = tempdir().unwrap();
        let tray_exe = temp.path().join(if cfg!(windows) {
            "filefind-tray.exe"
        } else {
            "filefind-tray"
        });
        let daemon_exe = temp
            .path()
            .join(if cfg!(windows) { "filefindd.exe" } else { "filefindd" });

        // Without a sibling binary, falls back to bare name on PATH.
        assert_eq!(
            resolve_daemon_executable(Some(&tray_exe)),
            PathBuf::from(if cfg!(windows) { "filefindd.exe" } else { "filefindd" })
        );

        // When sibling filefindd exists, resolves directly to its absolute path.
        fs::write(&daemon_exe, "").unwrap();
        assert_eq!(resolve_daemon_executable(Some(&tray_exe)), daemon_exe);
        assert_eq!(
            resolve_daemon_executable(None),
            PathBuf::from(if cfg!(windows) { "filefindd.exe" } else { "filefindd" })
        );
    }
}

#[cfg(test)]
mod test_about_metadata {
    use super::*;

    #[test]
    fn shows_the_package_version() {
        let metadata = about_metadata();
        assert_eq!(metadata.version.as_deref(), Some(cli_tools_version::PACKAGE_VERSION));
        assert_eq!(metadata.short_version, None);
    }

    #[test]
    fn comments_and_credits_show_the_build_details() {
        let metadata = about_metadata();
        let comments = metadata.comments.unwrap();
        let credits = metadata.credits.unwrap();
        assert!(comments.starts_with("Fast file indexing and search\n\n"));
        for value in [
            cli_tools_version::GIT_COMMIT,
            cli_tools_version::GIT_BRANCH,
            cli_tools_version::RUST_VERSION,
        ] {
            assert!(comments.contains(value), "{value} missing from comments:\n{comments}");
            assert!(credits.contains(value), "{value} missing from credits:\n{credits}");
        }
        assert!(credits.contains("Built:"));
        assert!(credits.contains(" UTC"));
    }
}

#[cfg(test)]
#[cfg(not(windows))]
mod test_unix_daemon_launcher {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    /// Write an executable shell script at `path`.
    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn launcher_reports_nonzero_exit_and_stderr() {
        let temp = tempdir().unwrap();
        let script = temp.path().join("fake-filefindd");
        write_script(&script, "#!/bin/sh\necho 'daemon failed to bind socket' >&2\nexit 7\n");

        let error = run_daemon_launcher(&script).expect_err("non-zero launcher exit should return an error");
        let message = format!("{error:#}");
        assert!(
            message.contains("daemon failed to bind socket"),
            "error should include launcher stderr: {message}"
        );
    }

    #[test]
    fn launcher_reaps_child_process_without_leaving_zombie() {
        let temp = tempdir().unwrap();
        let pid_file = temp.path().join("child.pid");
        let script = temp.path().join("fake-filefindd");
        write_script(
            &script,
            &format!("#!/bin/sh\necho $$ > '{}'\nexit 0\n", pid_file.display()),
        );

        run_daemon_launcher(&script).unwrap();

        // Give an unreaped child a moment to finish if spawn() returned early.
        let mut pid = String::new();
        for _ in 0..20 {
            if let Ok(content) = fs::read_to_string(&pid_file)
                && !content.trim().is_empty()
            {
                pid = content.trim().to_string();
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!pid.is_empty(), "launcher script should have run and recorded its PID");

        // Wait briefly for the child to exit if spawn() did not wait on it.
        std::thread::sleep(Duration::from_millis(50));

        let ps_output = Command::new("ps").args(["-o", "stat=", "-p", &pid]).output().unwrap();
        let state = String::from_utf8_lossy(&ps_output.stdout).trim().to_string();
        assert!(
            !state.starts_with('Z'),
            "launcher child {pid} was left as a zombie process (state={state:?})"
        );
    }
}

#[cfg(test)]
mod test_web_launcher {
    use std::io::Write;
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn formats_ipv4_hostname_and_ipv6_web_urls() {
        assert_eq!(format_web_url("127.0.0.1", 7878), "http://127.0.0.1:7878");
        assert_eq!(format_web_url("localhost", 8080), "http://localhost:8080");
        assert_eq!(format_web_url("::1", 7878), "http://[::1]:7878");
    }

    #[test]
    fn resolves_sibling_filefind_cli_executable() {
        let temp = tempfile::tempdir().unwrap();
        let tray_path = temp.path().join("filefind-tray");
        let cli_name = if cfg!(windows) { "filefind.exe" } else { "filefind" };
        let cli_path = temp.path().join(cli_name);
        std::fs::write(&cli_path, b"fake").unwrap();

        assert_eq!(resolve_cli_executable(Some(&tray_path)), cli_path);
        assert_eq!(resolve_cli_executable(None), PathBuf::from(cli_name));
    }

    #[test]
    fn probes_running_health_endpoint_and_enforces_identity_and_policy() {
        let valid_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let valid_port = valid_listener.local_addr().unwrap().port();
        let valid_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = valid_listener.accept() {
                let mut discard = [0u8; 512];
                let _ = stream.read(&mut discard);
                let body = r#"{"service":"filefind-web","status":"ok","source":"embedded_daemon","generation":1,"allow_mutations":true,"database_id":"/db/a.redb"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let probe = probe_web_health("127.0.0.1", valid_port);
        valid_thread.join().unwrap();
        assert!(matches!(probe, TrayWebProbe::FilefindWeb(_)));
        assert_eq!(
            evaluate_tray_web_reuse(probe.clone(), "/db/a.redb", true, true, "http://127.0.0.1:7878"),
            TrayWebReuse::ReuseExisting
        );
        assert!(matches!(
            evaluate_tray_web_reuse(probe.clone(), "/db/a.redb", false, true, "http://127.0.0.1:7878"),
            TrayWebReuse::Refuse(_)
        ));
        assert!(matches!(
            evaluate_tray_web_reuse(probe, "/db/other.redb", true, true, "http://127.0.0.1:7878"),
            TrayWebReuse::Refuse(_)
        ));

        // Unrelated HTTP server returning {"status":"ok"} must NOT be treated as filefind-web.
        let other_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_port = other_listener.local_addr().unwrap().port();
        let other_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = other_listener.accept() {
                let mut discard = [0u8; 512];
                let _ = stream.read(&mut discard);
                let body = r#"{"status":"ok"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        assert_eq!(probe_web_health("127.0.0.1", other_port), TrayWebProbe::OtherListener);
        other_thread.join().unwrap();

        // Closed port and ephemeral port 0 return NotRunning.
        assert_eq!(probe_web_health("127.0.0.1", valid_port), TrayWebProbe::NotRunning);
        assert_eq!(probe_web_health("127.0.0.1", 0), TrayWebProbe::NotRunning);
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_windows_process_control {
    use super::*;

    /// Start a console program without a window that runs for about a minute unless it is stopped.
    fn spawn_long_running_process() -> Child {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap()
    }

    #[test]
    fn stops_a_running_web_process_and_reaps_it() {
        let mut web_process = spawn_long_running_process();
        assert!(
            web_process.try_wait().unwrap().is_none(),
            "the process should be running"
        );
        let start = Instant::now();

        stop_web_process(&mut web_process);

        assert!(web_process.try_wait().unwrap().is_some(), "the process should be gone");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stopping_a_process_that_already_exited_only_reaps_it() {
        let mut web_process = Command::new("cmd")
            .args(["/C", "exit", "3"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let status = web_process.wait().unwrap();

        stop_web_process(&mut web_process);

        assert_eq!(status.code(), Some(3));
        assert_eq!(web_process.try_wait().unwrap(), Some(status));
    }

    #[test]
    fn the_worker_stops_within_the_wait_when_asked_to_shut_down() {
        let (command_sender, command_receiver) = mpsc::channel::<WorkerCommand>();
        let (_status_sender, status_receiver) = mpsc::channel::<DaemonStatus>();
        let thread = std::thread::spawn(move || {
            let mut web_process = spawn_long_running_process();
            while !matches!(
                command_receiver.recv(),
                Ok(WorkerCommand::Shutdown) | Err(mpsc::RecvError)
            ) {}
            stop_web_process(&mut web_process);
        });
        let worker = IpcWorkerHandle {
            command_sender,
            status_receiver,
            thread,
        };

        worker.shut_down();

        assert!(worker.thread.is_finished(), "shutting down should wait for the worker");
    }

    #[test]
    fn wide_strings_end_with_a_single_nul() {
        assert_eq!(to_wide(OsStr::new("open")), [111, 112, 101, 110, 0]);
        assert_eq!(to_wide(OsStr::new("")), [0]);
    }
}

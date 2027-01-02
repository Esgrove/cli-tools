# filefind-tray agent notes

The `filefind-tray` system tray application that controls the filefind daemon over IPC.
See `crates/filefind-common/AGENTS.md` for the IPC protocol,
and the root `AGENTS.md` for the general workspace rules.

## Modules

- `main.rs` - Tray app entry point
- `app.rs` - Main application logic and event loop
- `icons.rs` - Tray icon generation

## Behaviour

- Minimal UI for daemon control on Windows, macOS, and Linux.
- The icon color shows the daemon status: green when running, gray when stopped, and orange while scanning.
- Menu items: Start, Stop, Rescan, Open Web UI, About, and Quit
  (Quit exits the tray, stops the `filefind web` process the tray started, and leaves a running daemon intact).
- Open Web UI probes the configured `[web]` loopback `/api/health` endpoint,
  reusing an active dashboard in the default browser or spawning the sibling `filefind web` process when none is listening.
  The tray remembers the process it started and its port.
  When that dashboard no longer fits the daemon, as after the daemon started or stopped, it is replaced.
  A dashboard of anything else that does not fit is an error.
  With `port = 0` the tray picks the free port itself, so the next click finds the dashboard again.
- The tooltip shows the indexed file and directory counts.
- Platform event loops:
  main-thread `AppKit` accessory app on macOS (event loop initialized before status item creation),
  Win32 message pump on Windows, and GTK event loop on Linux.
- Synchronous IPC polling and daemon actions run on a background worker thread so the UI thread never blocks.

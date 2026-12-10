//! Capture the raw `notify` events of watched paths for the filefind-daemon watcher fixtures.
//!
//! Watches the given paths recursively with the same `notify` watcher the daemon uses,
//! and writes every event as one JSON line with its time, kind, paths, and rescan flag,
//! until Ctrl+C or Enter stops it.
//! It only observes, so moving or renaming files while it runs is what produces the capture.
//! The lines hold real paths, so sanitize them with `build_fixtures.py` before committing.
//!
//! ```shell
//! cargo run --example watch_capture -- --output captures/watch.jsonl --seconds 900 X:\ Z:\DATA \\192.168.1.106\Home
//! ```

use std::fs::File;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};

/// Capture raw file watcher events of network shares or local folders.
#[derive(Parser)]
struct Arguments {
    /// JSON lines file to write the events to
    #[arg(short, long)]
    output: PathBuf,

    /// Stop after this many seconds instead of when Enter is pressed
    #[arg(short, long)]
    seconds: Option<u64>,

    /// Paths to watch recursively
    #[arg(required = true)]
    paths: Vec<PathBuf>,
}

/// Watch the requested directories and record raw filesystem events as JSON lines.
fn main() -> Result<()> {
    let arguments = Arguments::parse();
    let mut output =
        File::create(&arguments.output).with_context(|| format!("Failed to create {}", arguments.output.display()))?;
    let (sender, receiver) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(move |event| {
        let _ = sender.send(event);
    })
    .context("Failed to create the file watcher")?;
    for path in &arguments.paths {
        watcher
            .watch(path, RecursiveMode::Recursive)
            .with_context(|| format!("Failed to watch {}", path.display()))?;
        eprintln!("Watching {}", path.display());
    }
    let (stop_sender, stop_receiver) = mpsc::channel::<()>();
    let duration = arguments.seconds.map(Duration::from_secs);
    if let Some(duration) = duration {
        eprintln!(
            "Capturing to {} for {}s",
            arguments.output.display(),
            duration.as_secs()
        );
    } else {
        eprintln!("Capturing to {}, press Enter to stop", arguments.output.display());
        std::thread::spawn(move || {
            let _ = std::io::stdin().lock().lines().next();
            let _ = stop_sender.send(());
        });
    }

    let started = Instant::now();
    let mut count = 0usize;
    while stop_receiver.try_recv().is_err() && duration.is_none_or(|duration| started.elapsed() < duration) {
        let Ok(result) = receiver.recv_timeout(Duration::from_millis(200)) else {
            continue;
        };
        let line = match result {
            Ok(event) => serde_json::json!({
                "milliseconds": started.elapsed().as_millis(),
                "kind": kind_label(event.kind),
                "paths": event.paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
                "need_rescan": event.need_rescan(),
            }),
            Err(error) => serde_json::json!({
                "milliseconds": started.elapsed().as_millis(),
                "kind": "error",
                "error": error.to_string(),
                "paths": error.paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>(),
            }),
        };
        writeln!(output, "{line}")?;
        output.flush()?;
        count += 1;
    }
    eprintln!("Captured {count} events");
    Ok(())
}

/// A stable label of an event kind, which the fixture replay maps back to the same kind.
fn kind_label(kind: EventKind) -> String {
    let label = match kind {
        EventKind::Create(_) => "create",
        EventKind::Remove(_) => "remove",
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => "rename-from",
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => "rename-to",
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => "rename-both",
        EventKind::Modify(ModifyKind::Name(_)) => "rename-any",
        EventKind::Modify(_) => "modify",
        EventKind::Access(_) => "access",
        EventKind::Any => "any",
        EventKind::Other => "other",
    };
    label.to_string()
}

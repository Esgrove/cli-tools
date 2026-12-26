//! Progress bars and messages of a running job, and handing its changes to the filefind index.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use cli_tools_common::{format_size, print_warning};
use cli_tools_filemove::index_sync::DEFAULT_INTERVAL;
use cli_tools_filemove::observer::FileNumber;
use cli_tools_filemove::{FileOutcome, FileResult, IndexSync, Operation, TransferEvent, TransferObserver};
use colored::Colorize;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

/// Smallest file that gets its own bar. Smaller ones are done before anyone could read it.
const FILE_BAR_SIZE: u64 = 64 * 1024 * 1024;

/// Time between two updates of the elapsed time while no bytes arrive.
const TICK_INTERVAL: Duration = Duration::from_millis(200);

/// Shows the events of one job.
pub struct Reporter {
    /// Whether the job copies or moves.
    operation: Operation,
    /// Print every file.
    verbose: bool,
    /// Draws all bars.
    bars: MultiProgress,
    /// Bar of the whole job.
    job_bar: ProgressBar,
    /// The large files that are being copied.
    files: Mutex<HashMap<FileNumber, FileBar>>,
    /// Passes changes to the filefind index while the job runs.
    index: IndexSync,
}

/// A file in flight.
struct FileBar {
    /// Bytes copied so far.
    copied: u64,
    /// The bar, for a large file.
    bar: Option<ProgressBar>,
}

impl Reporter {
    /// Create the bars of a job.
    pub fn new(operation: Operation, verbose: bool) -> Self {
        let bars = MultiProgress::new();
        let style = ProgressStyle::with_template(
            "[{elapsed_precise}] {bar:40.cyan/blue} {bytes}/{total_bytes} {bytes_per_sec} {eta} {msg}",
        );
        let job_bar = bars.add(ProgressBar::new(0));
        job_bar.set_style(style.unwrap_or_else(|_| ProgressStyle::default_bar()));
        job_bar.enable_steady_tick(TICK_INTERVAL);
        let printer = bars.clone();
        let index = IndexSync::new(DEFAULT_INTERVAL, move |changes| {
            let warnings = filefind_common::enqueue_default(changes);
            printer.suspend(|| {
                for warning in &warnings {
                    print_warning!("{warning}");
                }
            });
        });
        Self {
            operation,
            verbose,
            bars,
            job_bar,
            files: Mutex::default(),
            index,
        }
    }

    /// The bars, for printing between them.
    pub fn bars(&self) -> MultiProgress {
        self.bars.clone()
    }

    /// Remove the bars and hand over the last changes.
    pub fn finish(self) {
        self.job_bar.finish_and_clear();
    }

    /// Show a file that starts.
    fn start_file(&self, file: FileNumber, name: String, size: u64) {
        let bar = (size >= FILE_BAR_SIZE).then(|| {
            let style =
                ProgressStyle::with_template("  {bar:30.green/white} {percent:>3}% {bytes_per_sec} {msg}{prefix}");
            let bar = self.bars.insert_before(&self.job_bar, ProgressBar::new(size));
            bar.set_style(style.unwrap_or_else(|_| ProgressStyle::default_bar()));
            bar.set_message(name);
            bar
        });
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file, FileBar { copied: 0, bar });
    }

    /// Change the bar of a file in flight.
    fn with_file(&self, file: FileNumber, change: impl FnOnce(&mut FileBar)) {
        if let Some(bar) = self.files.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&file) {
            change(bar);
        }
    }

    /// Remove the bar of a file, and return the bytes that were counted for it.
    fn end_file(&self, file: FileNumber) -> u64 {
        let ended = self.files.lock().unwrap_or_else(PoisonError::into_inner).remove(&file);
        ended.map_or(0, |ended| {
            if let Some(bar) = ended.bar {
                bar.finish_and_clear();
            }
            ended.copied
        })
    }

    /// Print what happened to a file, when it is worth a line.
    fn print_result(&self, result: &FileResult) {
        let source = result.source.display();
        match &result.outcome {
            FileOutcome::Failed(reason) => self.bars.suspend(|| {
                eprintln!("{} {source}: {reason}", "Failed".red());
            }),
            FileOutcome::Skipped(reason) => self.bars.suspend(|| {
                println!("{} {source}: {reason}", "Skipped".yellow());
            }),
            FileOutcome::Copied { .. } | FileOutcome::Renamed if self.verbose => self.bars.suspend(|| {
                let verb = match self.operation {
                    Operation::Copy => "Copied",
                    Operation::Move => "Moved",
                };
                println!("{} {source} -> {}", verb.green(), result.target.display());
            }),
            FileOutcome::Copied { .. } | FileOutcome::Renamed => {}
        }
    }
}

impl TransferObserver for Reporter {
    fn on_event(&self, event: TransferEvent<'_>) {
        match event {
            TransferEvent::Planned { files, bytes } => {
                self.job_bar.set_length(bytes);
                self.job_bar.set_message(format!("{files} files"));
            }
            TransferEvent::LowSpace { needed, available } => self.bars.suspend(|| {
                print_warning!(
                    "The target drive has {} free, but up to {} may be needed",
                    format_size(available),
                    format_size(needed)
                );
            }),
            TransferEvent::FileStarted { file, source, size, .. } => {
                let name = source
                    .file_name()
                    .map_or_default(|name| name.to_string_lossy().into_owned());
                self.start_file(file, name, size);
            }
            TransferEvent::FileRestarted(file) => self.with_file(file, |state| {
                self.job_bar
                    .set_position(self.job_bar.position().saturating_sub(state.copied));
                state.copied = 0;
                if let Some(bar) = &state.bar {
                    bar.reset();
                }
            }),
            TransferEvent::FileVerifying(file) => self.with_file(file, |state| {
                if let Some(bar) = &state.bar {
                    bar.set_prefix(" (verifying)");
                }
            }),
            TransferEvent::FileRetrying { error, delay, .. } => self.bars.suspend(|| {
                print_warning!("{error}, trying again in {} seconds", delay.as_secs());
            }),
            TransferEvent::FileFinished { file, result } => {
                let copied = self.end_file(file);
                self.job_bar.inc(result.size.saturating_sub(copied));
                self.print_result(result);
            }
            TransferEvent::FileStopped(file) => {
                self.end_file(file);
            }
            TransferEvent::DirectoryMoved { source, target } => self.bars.suspend(|| {
                println!("{} {} -> {}", "Moved".green(), source.display(), target.display());
            }),
            TransferEvent::Changed(change) => self.index.push(change.clone()),
            TransferEvent::Warning(message) => self.bars.suspend(|| print_warning!("{message}")),
        }
    }

    fn on_progress(&self, file: FileNumber, bytes: u64) {
        self.job_bar.inc(bytes);
        self.with_file(file, |state| {
            state.copied += bytes;
            if let Some(bar) = &state.bar {
                bar.inc(bytes);
            }
        });
    }
}

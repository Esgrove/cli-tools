//! Live `indicatif` progress reporting for `xtask clean`.
//!
//! Displays a single-line interactive spinner and progress bar on `stderr` during target discovery,
//! parallel cache scanning, and parallel deletion when running in rich interactive mode without `--quiet`.
//! In non-interactive, CI, plain, quiet, and test runs all updates are no-ops.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use cli_tools_common::{format_number, format_size};
use console::Term;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};

/// Maximum terminal redraw rate for `xtask clean` progress bars.
const CLEAN_DRAW_HZ: u8 = 15;

/// Interval between steady spinner ticks in milliseconds.
const STEADY_TICK_MS: u64 = 100;

/// Minimum interval between message refreshes triggered by high-frequency file scans.
const MESSAGE_REFRESH_INTERVAL_MS: u64 = 50;

/// Braille spinner frames matching the interactive `xtask` runner UI.
const SPINNER_TICKS: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "];

/// Progress observer for target scanning and cleanup execution.
pub trait CleanProgress: Send + Sync {
    /// Called once before scanning `total_targets` targets in parallel.
    fn on_scan_start(&self, _total_targets: usize) {}

    /// Called when a worker begins scanning the target named `label`.
    fn on_target_scan_start(&self, _label: &str) {}

    /// Called periodically from scan workers as files and bytes are measured.
    fn on_files_scanned(&self, _files: u64, _bytes: u64) {}

    /// Called when a worker finishes scanning the target named `label`.
    fn on_target_scan_finish(&self, _label: &str) {}

    /// Called once after all targets have been scanned.
    fn on_scan_finish(&self) {}

    /// Called once after confirmation before cleaning `total_targets` targets in parallel.
    fn on_clean_start(&self, _total_targets: usize) {}

    /// Called when a worker begins deleting the target named `label`.
    fn on_target_clean_start(&self, _label: &str) {}

    /// Called when a worker finishes deleting the target named `label`.
    fn on_target_clean_finish(&self, _label: &str, _freed_bytes: u64) {}

    /// Called once after all targets have been processed.
    fn on_clean_finish(&self) {}
}

/// No-op [`CleanProgress`] implementation used by library entry points and non-interactive callers.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopProgress;

/// Interactive `indicatif` progress bar for `xtask clean` discovery, scanning, and deletion.
pub struct CleanProgressBar {
    enabled: bool,
    colors_enabled: bool,
    bar: ProgressBar,
    started_at: Instant,
    files_scanned: AtomicU64,
    bytes_scanned: AtomicU64,
    freed_bytes: AtomicU64,
    last_refresh_ms: AtomicU64,
    active_targets: Mutex<Vec<String>>,
}

impl CleanProgress for NoopProgress {}

impl Drop for CleanProgressBar {
    fn drop(&mut self) {
        self.bar.finish_and_clear();
    }
}

impl CleanProgressBar {
    /// Create a progress bar that draws to `stderr` when `enabled` and attached to an interactive terminal.
    #[must_use]
    pub fn new(enabled: bool, colors_enabled: bool) -> Self {
        let interactive = enabled && !cfg!(test) && Term::stderr().is_term() && !console::is_dumb();
        let draw_target = if interactive {
            ProgressDrawTarget::stderr_with_hz(CLEAN_DRAW_HZ)
        } else {
            ProgressDrawTarget::hidden()
        };
        Self::with_draw_target(interactive, colors_enabled, draw_target)
    }

    /// Create a progress bar backed by a hidden draw target with `enabled = true` for deterministic tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn hidden_for_test(colors_enabled: bool) -> Self {
        Self::with_draw_target(true, colors_enabled, ProgressDrawTarget::hidden())
    }

    /// Construct a [`CleanProgressBar`] with an explicit draw target.
    fn with_draw_target(enabled: bool, colors_enabled: bool, draw_target: ProgressDrawTarget) -> Self {
        let bar = ProgressBar::with_draw_target(None, draw_target);
        Self {
            enabled,
            colors_enabled,
            bar,
            started_at: Instant::now(),
            files_scanned: AtomicU64::new(0),
            bytes_scanned: AtomicU64::new(0),
            freed_bytes: AtomicU64::new(0),
            last_refresh_ms: AtomicU64::new(0),
            active_targets: Mutex::new(Vec::new()),
        }
    }

    /// Show an indeterminate spinner while discovering project and global cache targets.
    pub fn start_discovery(&self) {
        if !self.enabled {
            return;
        }
        self.bar.reset();
        self.bar.set_style(build_spinner_style(self.colors_enabled));
        self.bar.set_message("Discovering build directories and caches...");
        self.bar.enable_steady_tick(Duration::from_millis(STEADY_TICK_MS));
    }

    /// Clear any active progress bar from the terminal.
    pub fn finish(&self) {
        self.bar.finish_and_clear();
    }

    /// Refresh the scanning progress message, throttling high-frequency file updates when `force` is `false`.
    fn refresh_scan_message(&self, force: bool) {
        if !self.enabled {
            return;
        }
        if !force {
            let now_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            let previous_ms = self.last_refresh_ms.load(Ordering::Relaxed);
            if now_ms.saturating_sub(previous_ms) < MESSAGE_REFRESH_INTERVAL_MS {
                return;
            }
            if self
                .last_refresh_ms
                .compare_exchange(previous_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
        }
        let files = self.files_scanned.load(Ordering::Relaxed);
        let bytes = self.bytes_scanned.load(Ordering::Relaxed);
        let active = self.lock_active();
        let message = format_scan_message(files, bytes, &active);
        drop(active);
        self.bar.set_message(message);
    }

    /// Refresh the cleanup progress message with cumulative freed bytes and active target labels.
    fn refresh_clean_message(&self) {
        if !self.enabled {
            return;
        }
        let freed = self.freed_bytes.load(Ordering::Relaxed);
        let active = self.lock_active();
        let message = format_clean_message(freed, &active);
        drop(active);
        self.bar.set_message(message);
    }

    /// Lock the active target list, recovering cleanly if a worker panicked.
    fn lock_active(&self) -> MutexGuard<'_, Vec<String>> {
        self.active_targets.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl CleanProgress for CleanProgressBar {
    fn on_scan_start(&self, total_targets: usize) {
        self.files_scanned.store(0, Ordering::Relaxed);
        self.bytes_scanned.store(0, Ordering::Relaxed);
        self.last_refresh_ms.store(0, Ordering::Relaxed);
        self.lock_active().clear();
        if !self.enabled {
            return;
        }
        if total_targets == 0 {
            self.bar.finish_and_clear();
            return;
        }
        self.bar.reset();
        self.bar.set_style(build_bar_style(self.colors_enabled, "targets"));
        self.bar.set_length(total_targets as u64);
        self.bar.set_position(0);
        self.bar.set_message("Scanning...");
        self.bar.enable_steady_tick(Duration::from_millis(STEADY_TICK_MS));
    }

    fn on_target_scan_start(&self, label: &str) {
        if !self.enabled {
            return;
        }
        self.lock_active().push(label.to_owned());
        self.refresh_scan_message(true);
    }

    fn on_files_scanned(&self, files: u64, bytes: u64) {
        if !self.enabled || (files == 0 && bytes == 0) {
            return;
        }
        self.files_scanned.fetch_add(files, Ordering::Relaxed);
        self.bytes_scanned.fetch_add(bytes, Ordering::Relaxed);
        self.refresh_scan_message(false);
    }

    fn on_target_scan_finish(&self, label: &str) {
        if !self.enabled {
            return;
        }
        remove_first_label(&mut self.lock_active(), label);
        self.bar.inc(1);
        self.refresh_scan_message(true);
    }

    fn on_scan_finish(&self) {
        self.lock_active().clear();
        self.bar.finish_and_clear();
    }

    fn on_clean_start(&self, total_targets: usize) {
        self.freed_bytes.store(0, Ordering::Relaxed);
        self.lock_active().clear();
        if !self.enabled {
            return;
        }
        if total_targets == 0 {
            self.bar.finish_and_clear();
            return;
        }
        self.bar.reset();
        self.bar.set_style(build_bar_style(self.colors_enabled, "cleaned"));
        self.bar.set_length(total_targets as u64);
        self.bar.set_position(0);
        self.bar.set_message("Cleaning...");
        self.bar.enable_steady_tick(Duration::from_millis(STEADY_TICK_MS));
    }

    fn on_target_clean_start(&self, label: &str) {
        if !self.enabled {
            return;
        }
        self.lock_active().push(label.to_owned());
        self.refresh_clean_message();
    }

    fn on_target_clean_finish(&self, label: &str, freed_bytes: u64) {
        if !self.enabled {
            return;
        }
        self.freed_bytes.fetch_add(freed_bytes, Ordering::Relaxed);
        remove_first_label(&mut self.lock_active(), label);
        self.bar.inc(1);
        self.refresh_clean_message();
    }

    fn on_clean_finish(&self) {
        self.lock_active().clear();
        self.bar.finish_and_clear();
    }
}

/// Remove the first occurrence of `label` from `active`.
fn remove_first_label(active: &mut Vec<String>, label: &str) {
    if let Some(index) = active.iter().position(|entry| entry == label) {
        active.remove(index);
    }
}

/// Format the live scanning status message from cumulative file/byte counts and active targets.
fn format_scan_message(files: u64, bytes: u64, active: &[String]) -> String {
    let active_summary = format_active_targets(active);
    if files == 0 && bytes == 0 {
        return if active_summary.is_empty() {
            "Scanning...".to_owned()
        } else {
            active_summary
        };
    }
    let file_word = if files == 1 { "file" } else { "files" };
    let counts = format!("{} {file_word} ({})", format_number(files), format_size(bytes));
    if active_summary.is_empty() {
        counts
    } else {
        format!("{counts} · {active_summary}")
    }
}

/// Format the live cleanup status message from freed bytes and active targets.
fn format_clean_message(freed_bytes: u64, active: &[String]) -> String {
    let active_summary = format_active_targets(active);
    if freed_bytes == 0 {
        return if active_summary.is_empty() {
            "Cleaning...".to_owned()
        } else {
            active_summary
        };
    }
    let freed = format!("{} freed", format_size(freed_bytes));
    if active_summary.is_empty() {
        freed
    } else {
        format!("{freed} · {active_summary}")
    }
}

/// Summarize currently active target labels into a concise one-line string.
fn format_active_targets(active: &[String]) -> String {
    match active {
        [] => String::new(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

/// Format elapsed progress time to tenths of a second (`1.2s`).
fn format_elapsed_tenths(state: &ProgressState, writer: &mut dyn std::fmt::Write) {
    let _ = write!(writer, "{:.1}s", state.elapsed().as_secs_f64());
}

/// Build the indeterminate spinner style used during target discovery.
fn build_spinner_style(colors_enabled: bool) -> ProgressStyle {
    let template = if colors_enabled {
        "{spinner:.cyan} {msg} ({elapsed_tenths})"
    } else {
        "{spinner} {msg} ({elapsed_tenths})"
    };
    ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
        .tick_strings(SPINNER_TICKS)
        .with_key("elapsed_tenths", format_elapsed_tenths)
}

/// Build the determinate bar style used during scanning and deletion.
fn build_bar_style(colors_enabled: bool, unit: &str) -> ProgressStyle {
    let template = if colors_enabled {
        format!("{{spinner:.cyan}} [{{bar:20.cyan/dim}}] {{pos}}/{{len}} {unit} │ {{elapsed_tenths}} │ {{wide_msg}}")
    } else {
        format!("{{spinner}} [{{bar:20}}] {{pos}}/{{len}} {unit} │ {{elapsed_tenths}} │ {{wide_msg}}")
    };
    ProgressStyle::with_template(&template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("█▓░")
        .tick_strings(SPINNER_TICKS)
        .with_key("elapsed_tenths", format_elapsed_tenths)
}

#[cfg(test)]
mod test_clean_progress {
    use super::*;

    #[test]
    fn formats_scan_and_clean_messages_with_counts_and_active_targets() {
        assert_eq!(format_scan_message(0, 0, &[]), "Scanning...");
        assert_eq!(
            format_scan_message(0, 0, &["cli-tools (Rust target)".to_owned()]),
            "cli-tools (Rust target)"
        );
        assert_eq!(format_scan_message(1, 512, &[]), "1 file (512 B)");
        assert_eq!(
            format_scan_message(
                12_345,
                2 * 1024 * 1024,
                &["cli-tools (Rust target)".to_owned(), "ccache".to_owned()]
            ),
            "12,345 files (2.00 MB) · cli-tools (Rust target) +1"
        );

        assert_eq!(format_clean_message(0, &[]), "Cleaning...");
        assert_eq!(
            format_clean_message(1024 * 1024, &["ccache".to_owned()]),
            "1.00 MB freed · ccache"
        );
    }

    #[test]
    fn progress_bar_transitions_through_discovery_scan_and_clean_phases() {
        let progress = CleanProgressBar::hidden_for_test(false);
        progress.start_discovery();
        assert_eq!(progress.bar.message(), "Discovering build directories and caches...");

        progress.on_scan_start(2);
        progress.on_target_scan_start("target-a");
        progress.on_target_scan_start("target-b");
        progress.on_files_scanned(10, 2048);
        progress.on_target_scan_finish("target-a");
        assert_eq!(progress.bar.position(), 1);
        assert_eq!(progress.bar.message(), "10 files (2.00 KB) · target-b");
        progress.on_target_scan_finish("target-b");
        assert_eq!(progress.bar.position(), 2);
        progress.on_scan_finish();

        progress.on_clean_start(1);
        progress.on_target_clean_start("target-a");
        progress.on_target_clean_finish("target-a", 4096);
        assert_eq!(progress.bar.position(), 1);
        assert_eq!(progress.bar.message(), "4.00 KB freed");
        progress.on_clean_finish();
    }
}

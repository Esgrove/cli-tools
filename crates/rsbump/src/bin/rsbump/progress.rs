//! Live progress of the projects `rsbump` is processing.
//!
//! `ProgressPrinter` shows a spinner line for each running project with its current step,
//! how long the step has run, and the latest line the step's command printed,
//! above an overall bar counting the finished projects.
//! Each finished project report is printed above the progress lines as one block.
//! When stderr is not a terminal, the progress lines are hidden and only the reports are printed.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use colored::Colorize;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use cli_tools_rsbump::{BumpObserver, Report};

use crate::report::{display_path, format_report};

/// How often the spinners and elapsed times redraw.
const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// Step shown for a project until its first named step starts.
const INITIAL_STEP: &str = "Bumping rust-version";

/// Template of the line shown for each running project.
const PROJECT_TEMPLATE: &str = "{spinner:.cyan} {prefix:.bold.magenta} {elapsed:.dim} {wide_msg}";

/// Template of the overall progress line below the project lines.
const OVERALL_TEMPLATE: &str = "[{elapsed_precise}] {bar:30.cyan/blue} {pos}/{len} projects";

/// Shows the live progress of every running project and prints each report when its project finishes.
pub struct ProgressPrinter<'a> {
    /// Directory that project paths are shown relative to.
    working_directory: Option<&'a Path>,
    /// Whether to print the output of successful commands and the steps that changed nothing.
    verbose: bool,
    /// Holds the project lines and the overall line.
    multi: MultiProgress,
    /// Counts the finished projects.
    overall: ProgressBar,
    /// The progress line of each running project by project root.
    active: Mutex<HashMap<PathBuf, ActiveProject>>,
}

/// The progress line of one running project.
struct ActiveProject {
    /// Spinner line of the project.
    bar: ProgressBar,
    /// Label of the current step, shown before the latest output line.
    step: String,
}

impl<'a> ProgressPrinter<'a> {
    /// Create a printer for `project_count` projects that shows paths relative to `working_directory`.
    pub fn new(project_count: usize, working_directory: Option<&'a Path>, verbose: bool) -> Self {
        let multi = MultiProgress::new();
        let overall = multi.add(ProgressBar::new(project_count as u64));
        overall.set_style(
            ProgressStyle::with_template(OVERALL_TEMPLATE)
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("=> "),
        );
        overall.enable_steady_tick(TICK_INTERVAL);
        Self {
            working_directory,
            verbose,
            multi,
            overall,
            active: Mutex::new(HashMap::new()),
        }
    }

    /// Remove the progress lines once every project is done.
    pub fn finish(&self) {
        for project in self.lock_active().drain().map(|(_, project)| project) {
            project.bar.finish_and_clear();
        }
        self.overall.finish_and_clear();
    }

    /// Lock the running projects, ignoring a panic on another thread.
    fn lock_active(&self) -> MutexGuard<'_, HashMap<PathBuf, ActiveProject>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl BumpObserver for ProgressPrinter<'_> {
    fn on_project_started(&self, root: &Path) {
        let bar = self.multi.insert_before(&self.overall, ProgressBar::new_spinner());
        bar.set_style(
            ProgressStyle::with_template(PROJECT_TEMPLATE).unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        bar.set_prefix(display_path(root, self.working_directory));
        bar.set_message(INITIAL_STEP);
        bar.enable_steady_tick(TICK_INTERVAL);
        self.lock_active().insert(
            root.to_path_buf(),
            ActiveProject {
                bar,
                step: INITIAL_STEP.to_string(),
            },
        );
    }

    fn on_step_started(&self, root: &Path, label: &str) {
        if let Some(project) = self.lock_active().get_mut(root) {
            project.step = label.to_string();
            project.bar.reset_elapsed();
            project.bar.set_message(label.to_string());
        }
    }

    fn on_step_output(&self, root: &Path, line: &str) {
        if let Some(project) = self.lock_active().get(root) {
            let plain = console::strip_ansi_codes(line);
            project
                .bar
                .set_message(format!("{}  {}", project.step, plain.trim().dimmed()));
        }
    }

    fn on_project_finished(&self, report: &Report) {
        let finished = self.lock_active().remove(&report.root);
        if let Some(project) = finished {
            project.bar.finish_and_clear();
            self.multi.remove(&project.bar);
        }
        let block = format_report(report, self.working_directory, self.verbose);
        self.multi.suspend(|| {
            // Printing is best effort, a closed stdout should not abort the remaining projects.
            let _ = writeln!(std::io::stdout().lock(), "{block}");
        });
        self.overall.inc(1);
    }
}

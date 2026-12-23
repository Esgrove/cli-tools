//! Universal cache checking and cleanup preset (`cache-check` and `cache-clean`).
//!
//! Merged into every project task file (unless `[clean].enabled = false`) and standalone Cargo workspaces
//! so any repository can run `xtask cache-check` or `xtask cache-clean`, or wire `builtin = "cache-check"`
//! and `builtin = "cache-clean"` into project task groups such as `install`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Result, bail};
use cli_tools_common::{count_label, format_size};

use crate::builtin::Builtin;
use crate::clean::{
    CleanOptions, CliCleanOverrides, RepoCleanConfig, discover_targets, execute_clean_with,
    format_builtin_check_summary, scan_targets, write_execution_summary, write_scan_report,
};
use crate::cli::UserConfig;
use crate::config::{GroupConfig, TaskConfig, TaskFile, default_priority};
use crate::platform::Platform;
use crate::scheduler::{TaskActionResult, TaskContext};
use crate::ui::StylePalette;

/// Built-in group checking build artifact and cache sizes.
const CACHE_CHECK_GROUP: &str = "cache-check";

/// Built-in group cleaning stale build artifacts and caches.
const CACHE_CLEAN_GROUP: &str = "cache-clean";

/// Preset task ID inside the `cache-check` group.
const CACHE_CHECK_TASK: &str = "clean-cache-check";

/// Preset task ID inside the `cache-clean` group.
const CACHE_CLEAN_TASK: &str = "clean-cache-clean";

/// Builtin name for read-only cache size checking and threshold warnings.
pub(super) const CACHE_CHECK_BUILTIN: &str = "cache-check";

/// Builtin name for non-interactive project cache cleanup.
pub(super) const CACHE_CLEAN_BUILTIN: &str = "cache-clean";

/// Builtin names provided by the universal clean preset.
pub(super) const BUILTIN_NAMES: &[&str] = &[CACHE_CHECK_BUILTIN, CACHE_CLEAN_BUILTIN];

/// Lock held by `cache-clean` so it never deletes `target/` while Cargo is building.
const CARGO_TARGET_LOCK: &str = "cargo-target";

/// The universal clean preset task file declaring the `cache-check` and `cache-clean` groups.
pub(super) fn task_file() -> TaskFile {
    let mut task_file = TaskFile {
        groups: BTreeMap::from([
            (
                CACHE_CHECK_GROUP.to_owned(),
                GroupConfig {
                    help: "Check project and cache sizes and warn when thresholds are exceeded".to_owned(),
                    tasks: vec![CACHE_CHECK_TASK.to_owned()],
                    ..GroupConfig::default()
                },
            ),
            (
                CACHE_CLEAN_GROUP.to_owned(),
                GroupConfig {
                    help: "Clean stale build artifacts and caches configured for this project".to_owned(),
                    tasks: vec![CACHE_CLEAN_TASK.to_owned()],
                    ..GroupConfig::default()
                },
            ),
        ]),
        tasks: vec![
            preset_task(
                CACHE_CHECK_TASK,
                "Check build cache sizes",
                CACHE_CHECK_BUILTIN,
                &[],
                "Scan build artifacts and configured caches and report sizes",
            ),
            preset_task(
                CACHE_CLEAN_TASK,
                "Clean build caches",
                CACHE_CLEAN_BUILTIN,
                &[CARGO_TARGET_LOCK],
                "Clean stale build artifacts and configured caches",
            ),
        ],
        ..TaskFile::default()
    };
    task_file.assign_task_groups();
    task_file
}

/// The `cache-check` and `cache-clean` builtins configured with the project's `[clean]` table.
pub(super) fn builtins(config: &RepoCleanConfig) -> BTreeMap<String, Arc<dyn Builtin>> {
    let check_config = config.clone();
    let clean_config = config.clone();
    let mut builtins: BTreeMap<String, Arc<dyn Builtin>> = BTreeMap::new();
    builtins.insert(
        CACHE_CHECK_BUILTIN.to_owned(),
        Arc::new(move |context: &TaskContext, log_path: &Path| run_cache_check(context, log_path, &check_config)),
    );
    builtins.insert(
        CACHE_CLEAN_BUILTIN.to_owned(),
        Arc::new(move |context: &TaskContext, log_path: &Path| run_cache_clean(context, log_path, &clean_config)),
    );
    builtins
}

/// Run a read-only cache size check, logging the full breakdown and emitting threshold warnings.
fn run_cache_check(context: &TaskContext, log_path: &Path, repo_config: &RepoCleanConfig) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }

    let user_config = UserConfig::load()?;
    let cli = CliCleanOverrides {
        dry_run: true,
        verbose: context.verbose,
        ..CliCleanOverrides::default()
    };
    let options = CleanOptions::resolve(
        &cli,
        Some(repo_config),
        &user_config.clean,
        Some(&context.repo_root),
        Platform::current(),
        true,
    )?;

    let discovery = discover_targets(&options, &context.repo_root)?;
    let report = scan_targets(discovery.targets, discovery.skipped, &options, SystemTime::now());

    let mut buffer = Vec::new();
    write_scan_report(
        &mut buffer,
        &report,
        &options,
        &StylePalette::new(false),
        Some(&context.repo_root),
    )?;
    log_buffer(context, log_path, &buffer)?;

    let summary_line = format_builtin_check_summary(&report);
    context.add_note(summary_line);
    for warning in &report.warnings {
        context.add_warning(warning.message.clone());
    }

    Ok(TaskActionResult::Passed)
}

/// Run non-interactive cache cleanup for the project, logging freed bytes as a summary note.
fn run_cache_clean(context: &TaskContext, log_path: &Path, repo_config: &RepoCleanConfig) -> Result<TaskActionResult> {
    if context.dry_run {
        return Ok(TaskActionResult::DryRun);
    }

    let user_config = UserConfig::load()?;
    let cli = CliCleanOverrides {
        dry_run: false,
        force: true,
        verbose: context.verbose,
        ..CliCleanOverrides::default()
    };
    let options = CleanOptions::resolve(
        &cli,
        Some(repo_config),
        &user_config.clean,
        Some(&context.repo_root),
        Platform::current(),
        true,
    )?;

    let discovery = discover_targets(&options, &context.repo_root)?;
    let report = scan_targets(discovery.targets, discovery.skipped, &options, SystemTime::now());

    let palette = StylePalette::new(false);
    let mut scan_buffer = Vec::new();
    write_scan_report(&mut scan_buffer, &report, &options, &palette, Some(&context.repo_root))?;
    log_buffer(context, log_path, &scan_buffer)?;

    let summary = execute_clean_with(&report, &options, false, |_| Ok(true))?;
    let mut exec_buffer = Vec::new();
    write_execution_summary(&mut exec_buffer, &summary, &palette)?;
    log_buffer(context, log_path, &exec_buffer)?;

    if !summary.errors.is_empty() {
        bail!(
            "Failed to clean {} target(s); see log for details",
            summary.errors.len()
        );
    }

    context.add_note(format!(
        "Freed {} across {}",
        format_size(summary.freed_bytes),
        count_label(summary.cleaned_targets, "target", "targets")
    ));
    Ok(TaskActionResult::Passed)
}

/// Write every line of a rendered UTF-8 report buffer to `log_path` and live preview.
fn log_buffer(context: &TaskContext, log_path: &Path, buffer: &[u8]) -> Result<()> {
    let text = String::from_utf8_lossy(buffer);
    for line in text.lines() {
        context.log_note(log_path, line)?;
    }
    Ok(())
}

/// Construct one preset task definition backed by `builtin`.
fn preset_task(id: &str, label: &str, builtin: &str, locks: &[&str], dry_run_summary: &str) -> TaskConfig {
    TaskConfig {
        id: id.to_owned(),
        label: label.to_owned(),
        priority: default_priority(),
        deps: Vec::new(),
        after: Vec::new(),
        locks: locks.iter().map(|&lock| lock.to_owned()).collect(),
        scopes: Vec::new(),
        groups: Vec::new(),
        when: None,
        platforms: Vec::new(),
        flags: Vec::new(),
        require_commands: Vec::new(),
        skip_if_missing: None,
        optional: false,
        env_profile: None,
        env: BTreeMap::new(),
        notes: Vec::new(),
        builtin: Some(builtin.to_owned()),
        command: None,
        commands: Vec::new(),
        dry_run_summary: Some(dry_run_summary.to_owned()),
    }
}

#[cfg(test)]
mod test_clean_preset {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn clean_preset_validates_and_registers_both_builtins() {
        let builtins_map = builtins(&RepoCleanConfig::default());
        let names: BTreeSet<String> = builtins_map.keys().cloned().collect();
        task_file().validate(&names).unwrap();
        assert!(names.contains(CACHE_CHECK_BUILTIN));
        assert!(names.contains(CACHE_CLEAN_BUILTIN));
    }
}

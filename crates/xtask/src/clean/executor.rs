//! Safe parallel cleanup execution, confirmation prompting, and Rust executable preservation.
//!
//! Re-checks dangerous-path guards and read-only filesystems immediately before removing each target,
//! preserves compiled Rust binaries when `keep_executables` is configured (`extract` or `same_dir`),
//! deletes entries in parallel with `rayon` across `Whole`, `Children`, and `Files` granularities,
//! and collects per-target errors so one failure never prevents cleaning remaining targets.

use std::fs;
use std::io::{self, IsTerminal};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cli_tools_common::{
    count_label, format_size, get_user_confirmation, is_read_only_filesystem, remove_empty_directories,
};
use rayon::prelude::*;

use super::config::{CleanGranularity, CleanOptions, CleanTargetCategory, KeepExecutables, validate_safe_target_path};
use super::progress::{CleanProgress, NoopProgress};
use super::report::format_age_filter;
use super::scanner::{ScanReport, ScannedTarget};

/// Extensions of non-executable artifacts that sit alongside binaries in Cargo profile directories.
#[cfg(unix)]
const NON_EXECUTABLE_EXTENSIONS: &[&str] = &["a", "d", "dylib", "o", "pdb", "rlib", "rmeta", "so"];

/// Top-level `target/` subdirectories that are never Cargo profile output directories or target triples.
const NON_PROFILE_TARGET_DIRS: &[&str] = &[
    "build",
    "criterion",
    "deps",
    "doc",
    "examples",
    "flycheck",
    "incremental",
    "llvm-cov",
    "llvm-cov-target",
    "mutants.out",
    "nextest",
    "package",
    "tmp",
    "wheels",
    "xtask-logs",
];

/// Cargo subdirectories inside a profile directory (or non-profile subdirs under a target triple) to skip.
const PROFILE_INTERNAL_DIRS: &[&str] = &["build", "deps", "doc", "examples", "incremental", "package", "tmp"];

/// Non-fatal error encountered while cleaning one target or entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanError {
    /// Human-readable label of the target that failed.
    pub label: String,
    /// Path that failed to clean.
    pub path: PathBuf,
    /// Error description.
    pub message: String,
}

/// Outcome of executing a cleanup pass over a [`ScanReport`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CleanSummary {
    /// Total bytes removed across all targets that succeeded.
    pub freed_bytes: u64,
    /// Number of targets with at least one removed entry.
    pub cleaned_targets: usize,
    /// Number of compiled Rust executables preserved via `keep_executables`.
    pub preserved_executables: usize,
    /// Non-fatal per-target or per-entry errors collected during cleanup.
    pub errors: Vec<CleanError>,
    /// True when the user declined the interactive confirmation prompt.
    pub cancelled: bool,
}

/// Outcome of cleaning a single [`ScannedTarget`].
#[derive(Default)]
struct TargetCleanOutcome {
    freed_bytes: u64,
    cleaned: bool,
    preserved_executables: usize,
    errors: Vec<CleanError>,
}

/// Compiled executable discovered inside a Rust `target/` profile directory.
struct DiscoveredExecutable {
    /// Absolute path to the binary inside `target/`.
    source: PathBuf,
    /// Path relative to `target/`, for example `release/xtask` or `x86_64-unknown-linux-gnu/release/xtask`.
    relative: PathBuf,
}

/// Result of preserving Rust executables prior to cleaning a `target/` directory.
struct PreservedExecutables {
    /// Number of executables copied or staged.
    count: usize,
    /// Temporary staging directory and relative paths to restore after deletion in `SameDir` mode.
    staged: Option<StagedExecutables>,
}

/// Staged executables awaiting restoration back into `target/` after cleaning.
struct StagedExecutables {
    /// Sibling directory holding the staged binaries.
    staging_dir: PathBuf,
    /// Paths of the binaries relative to `target/`.
    relative_paths: Vec<PathBuf>,
}

/// Execute cleanup for `report` using terminal detection and [`get_user_confirmation`] unless `options.force` is set.
///
/// # Errors
///
/// Returns an error if deletion is requested on a non-interactive terminal without `-f/--force`
/// or if reading confirmation from stdin fails.
pub fn execute_clean(report: &ScanReport, options: &CleanOptions) -> Result<CleanSummary> {
    execute_clean_with_progress(report, options, &NoopProgress)
}

/// Execute cleanup for `report` while reporting per-target deletion progress to `progress`.
///
/// # Errors
///
/// Returns an error if deletion is requested on a non-interactive terminal without `-f/--force`
/// or if reading confirmation from stdin fails.
pub fn execute_clean_with_progress(
    report: &ScanReport,
    options: &CleanOptions,
    progress: &dyn CleanProgress,
) -> Result<CleanSummary> {
    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    execute_clean_inner(
        report,
        options,
        is_tty,
        |prompt| get_user_confirmation(prompt, false).context("Failed to read confirmation from stdin"),
        progress,
    )
}

/// Execute cleanup for `report` with injectable TTY state and confirmation callback for deterministic testing.
///
/// # Errors
///
/// Returns an error if `!options.force` on a non-TTY or if `confirm` returns an error.
pub fn execute_clean_with<F>(
    report: &ScanReport,
    options: &CleanOptions,
    is_tty: bool,
    confirm: F,
) -> Result<CleanSummary>
where
    F: FnOnce(&str) -> Result<bool>,
{
    execute_clean_inner(report, options, is_tty, confirm, &NoopProgress)
}

/// Shared implementation for cleanup execution with injectable confirmation and progress observer.
fn execute_clean_inner<F>(
    report: &ScanReport,
    options: &CleanOptions,
    is_tty: bool,
    confirm: F,
    progress: &dyn CleanProgress,
) -> Result<CleanSummary>
where
    F: FnOnce(&str) -> Result<bool>,
{
    if options.dry_run || report.entries.is_empty() {
        return Ok(CleanSummary::default());
    }

    if !options.force {
        if !is_tty {
            bail!(
                "Refusing to delete caches without an interactive terminal. \
                 Pass -f/--force to confirm deletion, or -d/--dryrun to inspect sizes."
            );
        }
        let prompt = format_confirmation_prompt(report);
        if !confirm(&prompt)? {
            return Ok(CleanSummary {
                cancelled: true,
                ..CleanSummary::default()
            });
        }
    }

    progress.on_clean_start(report.entries.len());
    let outcomes: Vec<TargetCleanOutcome> = report
        .entries
        .par_iter()
        .map(|entry| {
            progress.on_target_clean_start(&entry.target.label);
            let outcome = clean_single_target(entry, options);
            progress.on_target_clean_finish(&entry.target.label, outcome.freed_bytes);
            outcome
        })
        .collect();
    progress.on_clean_finish();

    let mut summary = CleanSummary::default();
    for outcome in outcomes {
        summary.freed_bytes = summary.freed_bytes.saturating_add(outcome.freed_bytes);
        if outcome.cleaned {
            summary.cleaned_targets = summary.cleaned_targets.saturating_add(1);
        }
        summary.preserved_executables = summary
            .preserved_executables
            .saturating_add(outcome.preserved_executables);
        summary.errors.extend(outcome.errors);
    }
    Ok(summary)
}

/// Re-validate safety and read-only status, preserve executables if requested, and remove one target's stale data.
fn clean_single_target(entry: &ScannedTarget, options: &CleanOptions) -> TargetCleanOutcome {
    let target = &entry.target;
    if let Err(error) = validate_safe_target_path(&target.path, target.project_root.as_deref()) {
        return TargetCleanOutcome {
            errors: vec![CleanError {
                label: target.label.clone(),
                path: target.path.clone(),
                message: error.to_string(),
            }],
            ..TargetCleanOutcome::default()
        };
    }

    let meta = match fs::symlink_metadata(&target.path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return TargetCleanOutcome::default(),
        Err(error) => {
            return TargetCleanOutcome {
                errors: vec![CleanError {
                    label: target.label.clone(),
                    path: target.path.clone(),
                    message: error.to_string(),
                }],
                ..TargetCleanOutcome::default()
            };
        }
    };
    if !meta.file_type().is_dir() {
        return TargetCleanOutcome {
            errors: vec![CleanError {
                label: target.label.clone(),
                path: target.path.clone(),
                message: "Refusing to clean target that is no longer a real directory".to_owned(),
            }],
            ..TargetCleanOutcome::default()
        };
    }

    match is_read_only_filesystem(&target.path) {
        Ok(true) => {
            return TargetCleanOutcome {
                errors: vec![CleanError {
                    label: target.label.clone(),
                    path: target.path.clone(),
                    message: "Target is on a read-only filesystem".to_owned(),
                }],
                ..TargetCleanOutcome::default()
            };
        }
        Err(error) => {
            return TargetCleanOutcome {
                errors: vec![CleanError {
                    label: target.label.clone(),
                    path: target.path.clone(),
                    message: error.to_string(),
                }],
                ..TargetCleanOutcome::default()
            };
        }
        Ok(false) => {}
    }

    match target.granularity {
        CleanGranularity::Whole => clean_whole_target(entry, options),
        CleanGranularity::Children => clean_children_target(entry),
        CleanGranularity::Files => clean_files_target(entry),
    }
}

/// Remove a whole target directory, optionally preserving Rust executables or keeping the empty root directory.
fn clean_whole_target(entry: &ScannedTarget, options: &CleanOptions) -> TargetCleanOutcome {
    let target = &entry.target;
    let mut outcome = TargetCleanOutcome::default();

    let mut staged_for_restore: Option<StagedExecutables> = None;
    if target.category == CleanTargetCategory::Rust && options.keep_executables != KeepExecutables::None {
        match preserve_rust_executables(target, options.keep_executables) {
            Ok(preserved) => {
                outcome.preserved_executables = preserved.count;
                staged_for_restore = preserved.staged;
            }
            Err(error) => {
                outcome.errors.push(CleanError {
                    label: target.label.clone(),
                    path: target.path.clone(),
                    message: format!("Failed to preserve executables before cleaning: {error:#}"),
                });
                return outcome;
            }
        }
    }

    let removal_result = if target.keep_empty_dir {
        clear_directory_contents(&target.path)
    } else {
        fs::remove_dir_all(&target.path)
    };

    match removal_result {
        Ok(()) => {
            outcome.freed_bytes = entry.reclaimable_bytes;
            outcome.cleaned = true;
        }
        Err(error) => {
            outcome.errors.push(CleanError {
                label: target.label.clone(),
                path: target.path.clone(),
                message: error.to_string(),
            });
        }
    }

    if let Some(staged) = staged_for_restore
        && let Err(error) = restore_staged_executables(&staged, &target.path)
    {
        outcome.errors.push(CleanError {
            label: target.label.clone(),
            path: target.path.clone(),
            message: format!("Failed to restore preserved executables: {error:#}"),
        });
    }

    outcome
}

/// Remove only the stale immediate child entries recorded during `Children` scanning.
fn clean_children_target(entry: &ScannedTarget) -> TargetCleanOutcome {
    let target = &entry.target;
    let mut outcome = TargetCleanOutcome::default();

    for item in &entry.reclaimable_entries {
        match remove_entry_safely(&item.path) {
            Ok(true) => {
                outcome.freed_bytes = outcome.freed_bytes.saturating_add(item.bytes);
                outcome.cleaned = true;
            }
            Ok(false) => {}
            Err(error) => {
                outcome.errors.push(CleanError {
                    label: target.label.clone(),
                    path: item.path.clone(),
                    message: error.to_string(),
                });
            }
        }
    }

    outcome
}

/// Remove stale files recorded during `Files` scanning and prune newly emptied subdirectories.
fn clean_files_target(entry: &ScannedTarget) -> TargetCleanOutcome {
    let target = &entry.target;
    let mut outcome = TargetCleanOutcome::default();

    for item in &entry.reclaimable_entries {
        match remove_file_safely(&item.path) {
            Ok(true) => {
                outcome.freed_bytes = outcome.freed_bytes.saturating_add(item.bytes);
                outcome.cleaned = true;
            }
            Ok(false) => {}
            Err(error) => {
                outcome.errors.push(CleanError {
                    label: target.label.clone(),
                    path: item.path.clone(),
                    message: error.to_string(),
                });
            }
        }
    }

    if outcome.cleaned {
        let _ = remove_empty_directories(&target.path);
    }

    outcome
}

/// Preserve compiled binaries inside a Rust `target/` directory according to `mode`.
fn preserve_rust_executables(
    target: &super::config::CleanTarget,
    mode: KeepExecutables,
) -> Result<PreservedExecutables> {
    let executables = discover_rust_executables(&target.path);
    if executables.is_empty() {
        return Ok(PreservedExecutables { count: 0, staged: None });
    }

    let project_root = target
        .project_root
        .as_deref()
        .or_else(|| target.path.parent())
        .context("Rust target directory has no parent directory")?;

    match mode {
        KeepExecutables::None => Ok(PreservedExecutables { count: 0, staged: None }),
        KeepExecutables::Extract => {
            let destination_root = project_root.join("executables");
            for executable in &executables {
                let destination = destination_root.join(&executable.relative);
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;
                }
                fs::copy(&executable.source, &destination).with_context(|| {
                    format!(
                        "Failed to copy {} to {}",
                        executable.source.display(),
                        destination.display()
                    )
                })?;
            }
            Ok(PreservedExecutables {
                count: executables.len(),
                staged: None,
            })
        }
        KeepExecutables::SameDir => {
            let staged = stage_executables_for_same_dir(&executables, project_root, &target.path)?;
            Ok(PreservedExecutables {
                count: executables.len(),
                staged: Some(staged),
            })
        }
    }
}

/// Move `executables` into a temporary sibling directory and roll back any already-moved files on error.
fn stage_executables_for_same_dir(
    executables: &[DiscoveredExecutable],
    project_root: &Path,
    target_dir: &Path,
) -> Result<StagedExecutables> {
    let staging_dir = create_unique_staging_dir(project_root)?;
    let mut staged = StagedExecutables {
        staging_dir,
        relative_paths: Vec::with_capacity(executables.len()),
    };

    let stage_result: Result<()> = (|| {
        for executable in executables {
            let destination = staged.staging_dir.join(&executable.relative);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;
            }
            if fs::rename(&executable.source, &destination).is_err() {
                fs::copy(&executable.source, &destination).with_context(|| {
                    format!(
                        "Failed to stage {} to {}",
                        executable.source.display(),
                        destination.display()
                    )
                })?;
            }
            staged.relative_paths.push(executable.relative.clone());
        }
        Ok(())
    })();

    if let Err(error) = stage_result {
        if let Err(rollback_error) = restore_staged_executables(&staged, target_dir) {
            return Err(error.context(format!("Rollback also failed: {rollback_error}")));
        }
        return Err(error);
    }

    Ok(staged)
}

/// Move staged binaries back into `target_dir` at their original relative paths and remove the staging directory.
fn restore_staged_executables(staged: &StagedExecutables, target_dir: &Path) -> Result<()> {
    for relative in &staged.relative_paths {
        let source = staged.staging_dir.join(relative);
        let destination = target_dir.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        if fs::rename(&source, &destination).is_err() {
            fs::copy(&source, &destination).with_context(|| format!("Failed to restore {}", destination.display()))?;
        }
    }
    let _ = fs::remove_dir_all(&staged.staging_dir);
    Ok(())
}

/// Create a unique temporary sibling directory inside `parent` for `KeepExecutables::SameDir` staging.
fn create_unique_staging_dir(parent: &Path) -> Result<PathBuf> {
    let pid = std::process::id();
    for attempt in 0_u32..1000 {
        let candidate = parent.join(format!(".xtask-clean-keep-{pid}-{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to create staging dir {}", candidate.display()));
            }
        }
    }
    bail!("Failed to allocate a unique staging directory in {}", parent.display())
}

/// Find compiled binary executables directly inside Cargo profile directories (`<profile>` or `<triple>/<profile>`).
///
/// Discovers both built-in (`debug`, `release`) and custom Cargo profiles (for example `profiling`)
/// without following symbolic links or descending into `deps/`, `build/`, `examples/`, or `incremental/`.
fn discover_rust_executables(target_dir: &Path) -> Vec<DiscoveredExecutable> {
    let mut profile_dirs: Vec<PathBuf> = Vec::new();

    if let Ok(entries) = fs::read_dir(target_dir) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || NON_PROFILE_TARGET_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_dir()) {
                continue;
            }

            // Treat every non-excluded direct subdirectory as a candidate native profile directory.
            profile_dirs.push(path.clone());

            // Target-triple directories (which contain `-` and do not hold profile internals directly)
            // contain `<triple>/<profile>` directories beneath them.
            if !matches!(name_str.as_ref(), "debug" | "release")
                && name_str.contains('-')
                && !has_profile_internal_markers(&path)
                && let Ok(subentries) = fs::read_dir(&path)
            {
                for subentry in subentries.filter_map(Result::ok) {
                    let subpath = subentry.path();
                    let subname = subentry.file_name();
                    let subname_str = subname.to_string_lossy();
                    if subname_str.starts_with('.') || PROFILE_INTERNAL_DIRS.contains(&subname_str.as_ref()) {
                        continue;
                    }
                    if fs::symlink_metadata(&subpath).is_ok_and(|meta| meta.file_type().is_dir()) {
                        profile_dirs.push(subpath);
                    }
                }
            }
        }
    }

    let mut executables = Vec::new();
    for profile_dir in profile_dirs {
        let Ok(entries) = fs::read_dir(&profile_dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if is_rust_binary_file(&path)
                && let Ok(relative) = path.strip_prefix(target_dir).map(Path::to_path_buf)
            {
                executables.push(DiscoveredExecutable { source: path, relative });
            }
        }
    }
    executables.sort_by(|left, right| left.relative.cmp(&right.relative));
    executables
}

/// Whether `dir` directly contains Cargo profile-internal subdirectories (`deps` or `.fingerprint`).
fn has_profile_internal_markers(dir: &Path) -> bool {
    ["deps", ".fingerprint"]
        .iter()
        .any(|marker| fs::symlink_metadata(dir.join(marker)).is_ok_and(|meta| meta.file_type().is_dir()))
}

/// Whether `path` is a compiled Rust binary (regular file, executable, not a Cargo hashed test artifact).
fn is_rust_binary_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    if has_cargo_hash_suffix(path) {
        return false;
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    }
    #[cfg(unix)]
    {
        let executable = (meta.permissions().mode() & 0o111) != 0;
        let disallowed_extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                NON_EXECUTABLE_EXTENSIONS
                    .iter()
                    .any(|disallowed| extension.eq_ignore_ascii_case(disallowed))
            });
        executable && !disallowed_extension
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Whether `path`'s stem ends with Cargo's `-<16 hex chars>` artifact hash.
fn has_cargo_hash_suffix(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    stem.rsplit_once('-')
        .is_some_and(|(_, hash)| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Remove every child entry inside `dir` while leaving `dir` itself intact.
fn clear_directory_contents(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let _ = remove_entry_safely(&entry.path())?;
    }
    Ok(())
}

/// Remove a file, symlink, or directory without ever following a symbolic link.
///
/// Returns `Ok(true)` if the entry was removed, or `Ok(false)` if it was already absent.
fn remove_entry_safely(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(true)
}

/// Remove a regular file or symlink without ever removing a directory or following a symlink.
fn remove_file_safely(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_dir() {
        return Ok(false);
    }
    fs::remove_file(path)?;
    Ok(true)
}

/// Format the interactive confirmation prompt, including the age filter when all targets share one.
fn format_confirmation_prompt(report: &ScanReport) -> String {
    let size = format_size(report.reclaimable_bytes);
    let targets = count_label(report.entries.len(), "target", "targets");
    let shared_days = report
        .entries
        .first()
        .map(|first| first.target.days)
        .filter(|&days| report.entries.iter().all(|entry| entry.target.days == days));
    shared_days.map_or_else(
        || format!("Delete {size} across {targets}?"),
        |days| format!("Delete {size} across {targets} ({})?", format_age_filter(days)),
    )
}

#[cfg(test)]
mod test_executor {
    use std::time::{Duration, SystemTime};

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::clean::config::{CleanTarget, CleanTargetScope, CliCleanOverrides, UserCleanConfig};
    use crate::clean::scanner::scan_targets;

    fn resolved_options(dry_run: bool, force: bool, keep_executables: KeepExecutables) -> CleanOptions {
        let mut options = CleanOptions::resolve(
            &CliCleanOverrides {
                dry_run,
                force,
                ..CliCleanOverrides::default()
            },
            None,
            &UserCleanConfig::default(),
            None,
            "macos",
            false,
        )
        .unwrap();
        options.keep_executables = keep_executables;
        options
    }

    fn set_age_days(path: &Path, now: SystemTime, days_ago: u64) {
        let timestamp = now.checked_sub(Duration::from_secs(days_ago * 86_400)).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(timestamp).unwrap();
    }

    #[test]
    fn dry_run_leaves_all_files_untouched() {
        let tree = TempTree::new();
        tree.file_with("proj/target/debug/out", vec![b'x'; 500]);
        let target = CleanTarget {
            id: "rust-proj".to_owned(),
            alias: Some("rust".to_owned()),
            label: "proj".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("proj/target"),
            project_root: Some(tree.join("proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };
        let options = resolved_options(true, true, KeepExecutables::None);
        let report = scan_targets(vec![target], Vec::new(), &options, SystemTime::now());
        let summary = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap();

        assert_eq!(summary.freed_bytes, 0);
        assert!(tree.join("proj/target/debug/out").exists());
    }

    #[test]
    fn refuses_non_tty_without_force_and_honors_cancelled_confirmation() {
        let tree = TempTree::new();
        tree.file_with("proj/target/debug/out", vec![b'x'; 500]);
        let target = CleanTarget {
            id: "rust-proj".to_owned(),
            alias: None,
            label: "proj".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("proj/target"),
            project_root: Some(tree.join("proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };
        let options = resolved_options(false, false, KeepExecutables::None);
        let report = scan_targets(vec![target], Vec::new(), &options, SystemTime::now());

        let error = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap_err();
        assert!(error.to_string().contains("--force"));
        assert!(tree.join("proj/target/debug/out").exists());

        let mut seen_prompt = String::new();
        let cancelled = execute_clean_with(&report, &options, true, |prompt| {
            seen_prompt = prompt.to_owned();
            Ok(false)
        })
        .unwrap();
        assert!(cancelled.cancelled);
        assert!(seen_prompt.contains("(all ages)"), "{seen_prompt}");
        assert!(tree.join("proj/target/debug/out").exists());
    }

    #[test]
    fn cleans_whole_with_keep_empty_dir_and_children_and_files_granularities() {
        let now = SystemTime::now();
        let tree = TempTree::new();

        // Whole with keep_empty_dir
        tree.file_with("whole/debug/data", vec![b'a'; 1000]);

        // Children: one stale, one fresh
        let old_child = tree.file_with("children/stale/file", vec![b'b'; 800]);
        set_age_days(&old_child, now, 10);
        let new_child = tree.file_with("children/fresh/file", vec![b'c'; 800]);
        set_age_days(&new_child, now, 1);

        // Files: one stale in nested shard, one fresh in another shard
        let old_shard_file = tree.file_with("files/aa/old", vec![b'd'; 600]);
        set_age_days(&old_shard_file, now, 10);
        let fresh_shard_file = tree.file_with("files/bb/fresh", vec![b'e'; 600]);
        set_age_days(&fresh_shard_file, now, 1);

        let targets = vec![
            CleanTarget {
                id: "whole".to_owned(),
                alias: None,
                label: "whole".to_owned(),
                category: CleanTargetCategory::Custom,
                scope: CleanTargetScope::Global,
                path: tree.join("whole"),
                project_root: None,
                granularity: CleanGranularity::Whole,
                days: 0,
                keep_empty_dir: true,
            },
            CleanTarget {
                id: "children".to_owned(),
                alias: None,
                label: "children".to_owned(),
                category: CleanTargetCategory::Xcode,
                scope: CleanTargetScope::Global,
                path: tree.join("children"),
                project_root: None,
                granularity: CleanGranularity::Children,
                days: 7,
                keep_empty_dir: false,
            },
            CleanTarget {
                id: "files".to_owned(),
                alias: None,
                label: "files".to_owned(),
                category: CleanTargetCategory::Go,
                scope: CleanTargetScope::Global,
                path: tree.join("files"),
                project_root: None,
                granularity: CleanGranularity::Files,
                days: 7,
                keep_empty_dir: false,
            },
        ];

        let options = resolved_options(false, true, KeepExecutables::None);
        let report = scan_targets(targets, Vec::new(), &options, now);
        let summary = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap();

        assert_eq!(summary.cleaned_targets, 3);
        assert_eq!(summary.freed_bytes, 2400);
        assert_eq!(summary.errors, [] as [CleanError; 0]);

        assert!(tree.join("whole").is_dir());
        assert!(!tree.join("whole/debug").exists());
        assert!(!tree.join("children/stale").exists());
        assert!(tree.join("children/fresh/file").exists());
        assert!(!tree.join("files/aa/old").exists());
        assert!(!tree.join("files/aa").exists(), "emptied shard subdir should be pruned");
        assert!(tree.join("files/bb/fresh").exists());
    }

    #[cfg(unix)]
    #[test]
    fn keep_executables_extract_and_same_dir_preserve_rust_binaries() {
        let tree = TempTree::new();
        let make_exec = |relative: &str| {
            let path = tree.file_with(relative, b"#!/bin/sh\n");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        // Extract mode
        make_exec("extract_proj/target/release/mytool");
        tree.file_with("extract_proj/target/release/mytool.d", "deps");
        make_exec("extract_proj/target/release/mytool-0123456789abcdef");
        let extract_target = CleanTarget {
            id: "extract".to_owned(),
            alias: Some("rust".to_owned()),
            label: "extract".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("extract_proj/target"),
            project_root: Some(tree.join("extract_proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };
        let extract_options = resolved_options(false, true, KeepExecutables::Extract);
        let extract_report = scan_targets(vec![extract_target], Vec::new(), &extract_options, SystemTime::now());
        let extract_summary = execute_clean_with(&extract_report, &extract_options, false, |_| Ok(true)).unwrap();

        assert_eq!(extract_summary.preserved_executables, 1);
        assert!(!tree.join("extract_proj/target").exists());
        assert!(tree.join("extract_proj/executables/release/mytool").is_file());
        assert!(!tree.join("extract_proj/executables/release/mytool.d").exists());

        // SameDir mode
        make_exec("samedir_proj/target/release/mytool");
        tree.file_with("samedir_proj/target/release/deps/libfoo.rlib", "lib");
        let samedir_target = CleanTarget {
            id: "samedir".to_owned(),
            alias: Some("rust".to_owned()),
            label: "samedir".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("samedir_proj/target"),
            project_root: Some(tree.join("samedir_proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };
        let samedir_options = resolved_options(false, true, KeepExecutables::SameDir);
        let samedir_report = scan_targets(vec![samedir_target], Vec::new(), &samedir_options, SystemTime::now());
        let samedir_summary = execute_clean_with(&samedir_report, &samedir_options, false, |_| Ok(true)).unwrap();

        assert_eq!(samedir_summary.preserved_executables, 1);
        assert!(tree.join("samedir_proj/target/release/mytool").is_file());
        assert!(!tree.join("samedir_proj/target/release/deps").exists());
    }

    #[cfg(unix)]
    #[test]
    fn keep_executables_preserves_custom_profile_binaries_in_native_and_triple_dirs() {
        for mode in [KeepExecutables::Extract, KeepExecutables::SameDir] {
            let tree = TempTree::new();
            let make_exec = |relative: &str| {
                let path = tree.file_with(relative, b"#!/bin/sh\n");
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
                path
            };

            let native_bin = make_exec("proj/target/profiling/tool");
            make_exec("proj/target/aarch64-apple-darwin/profiling/tool");
            make_exec("proj/target/release-lto/tool");

            // Decoys that must never be preserved.
            make_exec("proj/target/profiling/deps/dep_bin");
            make_exec("proj/target/profiling/build/build_bin");
            make_exec("proj/target/profiling/examples/example_bin");
            make_exec("proj/target/profiling/tool-0123456789abcdef");
            tree.file_with("proj/target/profiling/tool.d", "deps");
            make_exec("proj/target/doc/doc_tool");
            make_exec("external_profile/outside_bin");
            assert!(cli_tools_common::test_support::create_symlink(
                &tree.join("external_profile"),
                &tree.join("proj/target/symlink_profile"),
            ));
            assert!(cli_tools_common::test_support::create_symlink(
                &native_bin,
                &tree.join("proj/target/profiling/symlink_bin"),
            ));

            let target = CleanTarget {
                id: "custom-profile".to_owned(),
                alias: Some("rust".to_owned()),
                label: "custom-profile".to_owned(),
                category: CleanTargetCategory::Rust,
                scope: CleanTargetScope::Project,
                path: tree.join("proj/target"),
                project_root: Some(tree.join("proj")),
                granularity: CleanGranularity::Whole,
                days: 0,
                keep_empty_dir: false,
            };
            let options = resolved_options(false, true, mode);
            let report = scan_targets(vec![target], Vec::new(), &options, SystemTime::now());
            let summary = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap();

            assert_eq!(summary.preserved_executables, 3, "mode {mode:?}");
            assert!(summary.errors.is_empty(), "{:?}", summary.errors);
            let preserved_root = match mode {
                KeepExecutables::Extract => tree.join("proj/executables"),
                KeepExecutables::SameDir => tree.join("proj/target"),
                KeepExecutables::None => unreachable!(),
            };
            assert!(preserved_root.join("profiling/tool").is_file(), "mode {mode:?}");
            assert!(
                preserved_root.join("aarch64-apple-darwin/profiling/tool").is_file(),
                "mode {mode:?}"
            );
            assert!(preserved_root.join("release-lto/tool").is_file(), "mode {mode:?}");
            assert!(!preserved_root.join("profiling/deps").exists());
            assert!(!preserved_root.join("profiling/build").exists());
            assert!(!preserved_root.join("profiling/examples").exists());
            assert!(!preserved_root.join("profiling/symlink_bin").exists());
            assert!(!preserved_root.join("symlink_profile").exists());
            assert!(!preserved_root.join("doc").exists());
            assert!(tree.join("external_profile/outside_bin").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn custom_profile_preservation_failure_aborts_before_removing_target() {
        let tree = TempTree::new();
        let tool = tree.file_with("proj/target/profiling/tool", b"#!/bin/sh\n");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        // Blocking file where `proj/executables` would be created forces Extract preservation to fail.
        tree.file_with("proj/executables", "blocking regular file");

        let target = CleanTarget {
            id: "extract-fail".to_owned(),
            alias: Some("rust".to_owned()),
            label: "extract-fail".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("proj/target"),
            project_root: Some(tree.join("proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };
        let options = resolved_options(false, true, KeepExecutables::Extract);
        let report = scan_targets(vec![target], Vec::new(), &options, SystemTime::now());
        let summary = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap();

        assert_eq!(summary.cleaned_targets, 0);
        assert_eq!(summary.errors.len(), 1);
        assert!(tool.is_file(), "target must remain intact when preservation fails");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_child_is_unlinked_without_deleting_external_target() {
        let tree = TempTree::new();
        let external = tree.file_with("external/precious.txt", "keep me");
        tree.dir("cache");
        assert!(cli_tools_common::test_support::create_symlink(
            &tree.join("external"),
            &tree.join("cache/link_dir")
        ));

        let target = CleanTarget {
            id: "cache".to_owned(),
            alias: None,
            label: "cache".to_owned(),
            category: CleanTargetCategory::Custom,
            scope: CleanTargetScope::Global,
            path: tree.join("cache"),
            project_root: None,
            granularity: CleanGranularity::Children,
            days: 0,
            keep_empty_dir: false,
        };
        let options = resolved_options(false, true, KeepExecutables::None);
        let report = scan_targets(vec![target], Vec::new(), &options, SystemTime::now());
        let summary = execute_clean_with(&report, &options, false, |_| Ok(true)).unwrap();

        assert_eq!(summary.cleaned_targets, 1);
        assert!(!tree.join("cache/link_dir").exists());
        assert!(external.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn same_dir_staging_failure_rolls_back_moved_executables_and_removes_staging_dir() {
        let tree = TempTree::new();
        let alpha = tree.file_with("proj/target/debug/alpha", b"#!/bin/sh\necho alpha\n");
        let beta = tree.file_with("proj/target/release/beta", b"#!/bin/sh\necho beta\n");
        let release_dir = tree.join("proj/target/release");
        fs::set_permissions(&alpha, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&beta, fs::Permissions::from_mode(0o111)).unwrap();
        fs::set_permissions(&release_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let target = CleanTarget {
            id: "samedir-rollback".to_owned(),
            alias: Some("rust".to_owned()),
            label: "samedir-rollback".to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join("proj/target"),
            project_root: Some(tree.join("proj")),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        };

        let result = preserve_rust_executables(&target, KeepExecutables::SameDir);

        fs::set_permissions(&release_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&beta, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(result.is_err());
        assert!(alpha.is_file(), "earlier moved executable should be restored");
        assert!(beta.is_file(), "failing executable should still be in place");
        let leftover_staging = fs::read_dir(tree.join("proj"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".xtask-clean-keep-"));
        assert!(!leftover_staging, "temporary staging directory should be removed");
    }

    #[test]
    fn stage_executables_for_same_dir_rolls_back_when_later_entry_fails() {
        let tree = TempTree::new();
        let first = tree.file_with("proj/target/debug/alpha", b"alpha");
        let missing = tree.join("proj/target/release/missing");
        let executables = vec![
            DiscoveredExecutable {
                source: first.clone(),
                relative: PathBuf::from("debug/alpha"),
            },
            DiscoveredExecutable {
                source: missing,
                relative: PathBuf::from("release/missing"),
            },
        ];

        let result = stage_executables_for_same_dir(&executables, &tree.join("proj"), &tree.join("proj/target"));
        assert!(result.is_err());
        assert!(first.is_file(), "earlier staged executable should be restored");
        let leftover_staging = fs::read_dir(tree.join("proj"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".xtask-clean-keep-"));
        assert!(!leftover_staging, "temporary staging directory should be removed");
    }
}

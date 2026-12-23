//! Safe parallel cleanup execution, confirmation prompting, and Rust executable preservation.
//!
//! Re-checks dangerous-path guards and read-only filesystems immediately before removing each target,
//! preserves compiled Rust binaries when `keep_executables` is configured (`extract` or `same_dir`),
//! deletes entries in parallel with `rayon` across `Whole`, `Children`, and `Files` granularities,
//! and collects per-target errors so one failure never prevents cleaning remaining targets.
//! An entry that cannot be removed, such as a file another process holds open on Windows,
//! is reported and left behind while the rest of its target is still removed.

use std::fs;
use std::io::{self, IsTerminal};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use std::os::windows::fs::FileTypeExt;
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

/// Most entries left behind in one target that are reported one by one.
const MAX_REPORTED_LEFTOVERS: usize = 5;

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

/// One entry that a removal could not delete.
struct RemovalFailure {
    /// The entry left on disk.
    path: PathBuf,
    /// Why it could not be removed.
    message: String,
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

    let failures = remove_directory_tree(&target.path, target.keep_empty_dir);
    outcome.freed_bytes = freed_bytes(&target.path, entry.reclaimable_bytes, &failures);
    outcome.cleaned = failures.is_empty() || outcome.freed_bytes > 0;
    push_leftover_errors(&mut outcome.errors, &target.label, &target.path, failures);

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
        let Some(failures) = remove_entry_safely(&item.path) else {
            continue;
        };
        let freed = freed_bytes(&item.path, item.bytes, &failures);
        if failures.is_empty() || freed > 0 {
            outcome.freed_bytes = outcome.freed_bytes.saturating_add(freed);
            outcome.cleaned = true;
        }
        push_leftover_errors(&mut outcome.errors, &target.label, &item.path, failures);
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

/// Remove everything inside `directory`, and the directory itself unless `keep_directory` is set.
///
/// A link inside is removed without following it.
/// An entry that cannot be removed, such as a file another process holds open on Windows,
/// does not stop the removal of the rest. Returns the entries left behind, none when everything is gone.
fn remove_directory_tree(directory: &Path, keep_directory: bool) -> Vec<RemovalFailure> {
    let mut failures = Vec::new();
    if !keep_directory && fs::remove_dir_all(directory).is_ok() {
        return failures;
    }
    remove_directory_contents(directory, &mut failures);
    if !keep_directory && failures.is_empty() {
        record_removal(directory, fs::remove_dir(directory), &mut failures);
    }
    failures
}

/// Remove every entry inside `directory`, recording the ones that cannot be removed in `failures`.
///
/// A directory that still holds a recorded entry is left in place without another record.
fn remove_directory_contents(directory: &Path, failures: &mut Vec<RemovalFailure>) {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            record_removal(directory, Err(error), failures);
            return;
        }
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                record_removal(directory, Err(error), failures);
                continue;
            }
        };
        let file_type = match fs::symlink_metadata(&path) {
            Ok(meta) => meta.file_type(),
            Err(error) => {
                record_removal(&path, Err(error), failures);
                continue;
            }
        };
        if file_type.is_dir() {
            let failures_before = failures.len();
            remove_directory_contents(&path, failures);
            if failures.len() == failures_before {
                record_removal(&path, fs::remove_dir(&path), failures);
            }
        } else {
            record_removal(&path, remove_file_or_link(&path, file_type), failures);
        }
    }
}

/// Add a failed removal of `path` to `failures`. An entry that is already gone is not a failure.
fn record_removal(path: &Path, result: io::Result<()>, failures: &mut Vec<RemovalFailure>) {
    if let Err(error) = result
        && error.kind() != io::ErrorKind::NotFound
    {
        failures.push(RemovalFailure {
            path: path.to_path_buf(),
            message: error.to_string(),
        });
    }
}

/// Remove a file or a link of the given type, never what a link points to.
///
/// On Windows a junction or a directory symlink is a directory entry, which only a directory removal unlinks.
fn remove_file_or_link(path: &Path, file_type: fs::FileType) -> io::Result<()> {
    #[cfg(windows)]
    if file_type.is_symlink_dir() {
        return fs::remove_dir(path);
    }
    #[cfg(not(windows))]
    let _ = file_type;
    fs::remove_file(path)
}

/// Remove a file, link, or directory tree without ever following a link.
///
/// Returns the entries left behind, none when the entry is gone,
/// or `None` when there was no entry at `path` to begin with.
fn remove_entry_safely(path: &Path) -> Option<Vec<RemovalFailure>> {
    let mut failures = Vec::new();
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => return Some(remove_directory_tree(path, false)),
        Ok(meta) => record_removal(path, remove_file_or_link(path, meta.file_type()), &mut failures),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => record_removal(path, Err(error), &mut failures),
    }
    Some(failures)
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
    remove_file_or_link(path, meta.file_type())?;
    Ok(true)
}

/// Bytes a removal freed out of the `measured_bytes` the entry at `path` held before it.
///
/// Everything when nothing was left behind. Otherwise the measured size less what is still on disk,
/// and nothing when that cannot be measured.
fn freed_bytes(path: &Path, measured_bytes: u64, failures: &[RemovalFailure]) -> u64 {
    if failures.is_empty() {
        return measured_bytes;
    }
    remaining_bytes(path).map_or(0, |remaining| measured_bytes.saturating_sub(remaining))
}

/// Total size of the files still at or inside `path`, without following links.
///
/// Returns `None` when part of the tree cannot be read.
fn remaining_bytes(path: &Path) -> Option<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
    };
    if meta.file_type().is_file() {
        return Some(meta.len());
    }
    if !meta.file_type().is_dir() {
        return Some(0);
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path).ok()? {
        total = total.saturating_add(remaining_bytes(&entry.ok()?.path())?);
    }
    Some(total)
}

/// Report the entries a removal under `root` left behind, the first few one by one and the rest as a count.
fn push_leftover_errors(errors: &mut Vec<CleanError>, label: &str, root: &Path, failures: Vec<RemovalFailure>) {
    let unreported = failures.len().saturating_sub(MAX_REPORTED_LEFTOVERS);
    errors.extend(
        failures
            .into_iter()
            .take(MAX_REPORTED_LEFTOVERS)
            .map(|failure| CleanError {
                label: label.to_owned(),
                path: failure.path,
                message: failure.message,
            }),
    );
    if unreported > 0 {
        errors.push(CleanError {
            label: label.to_owned(),
            path: root.to_path_buf(),
            message: format!(
                "{unreported} more {} could not be removed",
                if unreported == 1 { "entry" } else { "entries" }
            ),
        });
    }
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
    use crate::platform::Platform;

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
            Platform::MacOs,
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

/// Tests of the Windows behavior: `.exe` detection, junctions, and files another process holds open.
#[cfg(test)]
#[cfg(windows)]
mod test_executor_windows {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::SystemTime;

    use cli_tools_common::test_support::{TempTree, create_junction};

    use super::*;
    use crate::clean::config::{CleanTarget, CleanTargetScope, CliCleanOverrides, UserCleanConfig};
    use crate::clean::scanner::scan_targets;
    use crate::platform::Platform;

    /// Share mode that lets other handles read an open file, but not delete or rename it.
    const FILE_SHARE_READ: u32 = 1;

    fn forced_options(keep_executables: KeepExecutables) -> CleanOptions {
        let mut options = CleanOptions::resolve(
            &CliCleanOverrides {
                force: true,
                ..CliCleanOverrides::default()
            },
            None,
            &UserCleanConfig::default(),
            None,
            Platform::Windows,
            false,
        )
        .unwrap();
        options.keep_executables = keep_executables;
        options
    }

    fn rust_target(tree: &TempTree, project: &str) -> CleanTarget {
        CleanTarget {
            id: project.to_owned(),
            alias: Some("rust".to_owned()),
            label: project.to_owned(),
            category: CleanTargetCategory::Rust,
            scope: CleanTargetScope::Project,
            path: tree.join(&format!("{project}/target")),
            project_root: Some(tree.join(project)),
            granularity: CleanGranularity::Whole,
            days: 0,
            keep_empty_dir: false,
        }
    }

    fn cache_target(tree: &TempTree, directory: &str, granularity: CleanGranularity) -> CleanTarget {
        CleanTarget {
            id: directory.to_owned(),
            alias: None,
            label: directory.to_owned(),
            category: CleanTargetCategory::Custom,
            scope: CleanTargetScope::Global,
            path: tree.join(directory),
            project_root: None,
            granularity,
            days: 0,
            keep_empty_dir: false,
        }
    }

    fn clean(targets: Vec<CleanTarget>, options: &CleanOptions) -> CleanSummary {
        let report = scan_targets(targets, Vec::new(), options, SystemTime::now());
        execute_clean_with(&report, options, false, |_| Ok(true)).unwrap()
    }

    fn lock_against_deletion(path: &Path) -> fs::File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap()
    }

    fn files_under(tree: &TempTree, prefix: &str) -> Vec<String> {
        tree.files()
            .into_iter()
            .filter(|file| file.starts_with(prefix))
            .collect()
    }

    #[test]
    fn keep_executables_extract_and_same_dir_preserve_exe_files() {
        let tree = TempTree::new();
        tree.file_with("extract_proj/target/release/mytool.exe", "binary");
        tree.file_with("extract_proj/target/release/mytool.d", "deps");
        tree.file_with("extract_proj/target/release/mytool.pdb", "symbols");
        tree.file_with("extract_proj/target/release/mytool", "no extension");
        tree.file_with("extract_proj/target/release/mytool-0123456789abcdef.exe", "hashed");
        tree.file_with("extract_proj/target/debug/UPPER.EXE", "binary");

        let extract_summary = clean(
            vec![rust_target(&tree, "extract_proj")],
            &forced_options(KeepExecutables::Extract),
        );

        assert_eq!(extract_summary.errors, [] as [CleanError; 0]);
        assert_eq!(extract_summary.preserved_executables, 2);
        assert!(!tree.join("extract_proj/target").exists());
        assert_eq!(
            files_under(&tree, "extract_proj/"),
            [
                "extract_proj/executables/debug/UPPER.EXE",
                "extract_proj/executables/release/mytool.exe"
            ]
        );

        tree.file_with("samedir_proj/target/release/mytool.exe", "binary");
        tree.file_with("samedir_proj/target/release/mytool.pdb", "symbols");
        tree.file_with("samedir_proj/target/release/deps/foo.rlib", "lib");

        let samedir_summary = clean(
            vec![rust_target(&tree, "samedir_proj")],
            &forced_options(KeepExecutables::SameDir),
        );

        assert_eq!(samedir_summary.errors, [] as [CleanError; 0]);
        assert_eq!(samedir_summary.preserved_executables, 1);
        assert_eq!(
            files_under(&tree, "samedir_proj/"),
            ["samedir_proj/target/release/mytool.exe"]
        );
    }

    #[test]
    fn keep_executables_preserves_custom_profile_exe_files_in_native_and_triple_directories() {
        for mode in [KeepExecutables::Extract, KeepExecutables::SameDir] {
            let tree = TempTree::new();
            tree.file_with("proj/target/profiling/tool.exe", "binary");
            tree.file_with("proj/target/x86_64-pc-windows-msvc/profiling/tool.exe", "binary");
            tree.file_with("proj/target/release-lto/tool.exe", "binary");

            // Decoys that must never be preserved.
            tree.file_with("proj/target/profiling/deps/dep_bin.exe", "binary");
            tree.file_with("proj/target/profiling/build/build_bin.exe", "binary");
            tree.file_with("proj/target/profiling/examples/example_bin.exe", "binary");
            tree.file_with("proj/target/profiling/tool-0123456789abcdef.exe", "binary");
            tree.file_with("proj/target/profiling/tool.d", "deps");
            tree.file_with("proj/target/profiling/tool.pdb", "symbols");
            tree.file_with("proj/target/doc/doc_tool.exe", "binary");
            tree.file_with("external_profile/outside_bin.exe", "binary");
            create_junction(
                &tree.join("external_profile"),
                &tree.join("proj/target/junction_profile"),
            );

            let summary = clean(vec![rust_target(&tree, "proj")], &forced_options(mode));

            assert_eq!(summary.errors, [] as [CleanError; 0], "mode {mode:?}");
            assert_eq!(summary.preserved_executables, 3, "mode {mode:?}");
            let preserved_root = match mode {
                KeepExecutables::Extract => "proj/executables",
                KeepExecutables::SameDir => "proj/target",
                KeepExecutables::None => unreachable!(),
            };
            assert_eq!(
                tree.files(),
                [
                    "external_profile/outside_bin.exe".to_owned(),
                    format!("{preserved_root}/profiling/tool.exe"),
                    format!("{preserved_root}/release-lto/tool.exe"),
                    format!("{preserved_root}/x86_64-pc-windows-msvc/profiling/tool.exe"),
                ],
                "mode {mode:?}"
            );
        }
    }

    #[test]
    fn preservation_failure_aborts_before_removing_the_target() {
        let tree = TempTree::new();
        let tool = tree.file_with("proj/target/profiling/tool.exe", "binary");
        // A regular file where `proj/executables` would be created makes the extraction fail.
        tree.file_with("proj/executables", "blocking regular file");

        let summary = clean(
            vec![rust_target(&tree, "proj")],
            &forced_options(KeepExecutables::Extract),
        );

        assert_eq!(summary.cleaned_targets, 0);
        assert_eq!(summary.freed_bytes, 0);
        assert_eq!(summary.errors.len(), 1);
        assert!(tool.is_file(), "target must remain intact when preservation fails");
    }

    #[test]
    fn a_junction_inside_a_target_is_unlinked_without_touching_what_it_points_to() {
        for granularity in [
            CleanGranularity::Children,
            CleanGranularity::Whole,
            CleanGranularity::Files,
        ] {
            for keep_empty_dir in [false, true] {
                let tree = TempTree::new();
                let external = tree.file_with("external/precious.txt", "keep me");
                tree.file_with("cache/nested/data.bin", vec![b'a'; 100]);
                create_junction(&tree.join("external"), &tree.join("cache/link_dir"));
                create_junction(&tree.join("external"), &tree.join("cache/nested/deep_link"));
                let mut target = cache_target(&tree, "cache", granularity);
                target.keep_empty_dir = keep_empty_dir;

                let summary = clean(vec![target], &forced_options(KeepExecutables::None));

                let case = format!("{granularity:?}, keep_empty_dir {keep_empty_dir}");
                assert_eq!(summary.errors, [] as [CleanError; 0], "{case}");
                assert_eq!(summary.cleaned_targets, 1, "{case}");
                assert_eq!(summary.freed_bytes, 100, "{case}");
                assert!(external.is_file(), "{case}");
                assert!(!tree.join("cache/nested/data.bin").exists(), "{case}");
                if granularity != CleanGranularity::Files {
                    assert!(fs::symlink_metadata(tree.join("cache/link_dir")).is_err(), "{case}");
                    assert!(!tree.join("cache/nested").exists(), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_target_that_is_a_junction_is_refused() {
        let tree = TempTree::new();
        let external = tree.file_with("external/debug/app.exe", "keep me");
        tree.file_with("proj/Cargo.toml", "[package]");
        create_junction(&tree.join("external"), &tree.join("proj/target"));
        let report = ScanReport {
            entries: vec![ScannedTarget {
                target: rust_target(&tree, "proj"),
                total_bytes: 7,
                reclaimable_bytes: 7,
                total_files: 1,
                reclaimable_files: 1,
                newest_modified: None,
                reclaimable_entries: Vec::new(),
                actionable: true,
                skip_reason: None,
            }],
            skipped: Vec::new(),
            warnings: Vec::new(),
            total_bytes: 7,
            reclaimable_bytes: 7,
        };

        let summary = execute_clean_with(&report, &forced_options(KeepExecutables::None), false, |_| Ok(true)).unwrap();

        assert_eq!(summary.cleaned_targets, 0);
        assert_eq!(summary.freed_bytes, 0);
        assert_eq!(summary.errors.len(), 1);
        assert!(
            summary.errors[0].message.contains("real directory"),
            "{:?}",
            summary.errors
        );
        assert!(external.is_file());
        assert!(fs::symlink_metadata(tree.join("proj/target")).is_ok());
    }

    #[test]
    fn a_file_held_open_is_left_behind_while_the_rest_of_a_whole_target_is_removed() {
        for keep_empty_dir in [false, true] {
            let tree = TempTree::new();
            let running = tree.file_with("proj/target/debug/app.exe", vec![b'x'; 500]);
            tree.file_with("proj/target/debug/deps/app.rlib", vec![b'y'; 1000]);
            tree.file_with("proj/target/release/big.bin", vec![b'z'; 2000]);
            tree.file_with("proj/target/a-first.bin", vec![b'w'; 300]);
            let mut target = rust_target(&tree, "proj");
            target.keep_empty_dir = keep_empty_dir;
            let options = forced_options(KeepExecutables::None);
            let lock = lock_against_deletion(&running);

            let summary = clean(vec![target.clone()], &options);

            assert_eq!(
                tree.files(),
                ["proj/target/debug/app.exe"],
                "keep_empty_dir {keep_empty_dir}"
            );
            assert_eq!(tree.dirs(), ["proj", "proj/target", "proj/target/debug"]);
            assert_eq!(summary.freed_bytes, 3300);
            assert_eq!(summary.cleaned_targets, 1);
            assert_eq!(summary.errors.len(), 1, "{:?}", summary.errors);
            assert_eq!(summary.errors[0].path, running);
            assert_eq!(summary.errors[0].label, "proj");

            drop(lock);
            let second = clean(vec![target], &options);

            assert_eq!(second.errors, [] as [CleanError; 0]);
            assert_eq!(second.freed_bytes, 500);
            assert_eq!(second.cleaned_targets, 1);
            assert_eq!(tree.join("proj/target").exists(), keep_empty_dir);
            assert_eq!(tree.files(), [] as [String; 0]);
        }
    }

    #[test]
    fn a_file_held_open_is_left_behind_while_the_rest_of_a_child_directory_is_removed() {
        let tree = TempTree::new();
        let held = tree.file_with("cache/crate-1.0.0/src/lib.rs", vec![b'x'; 500]);
        tree.file_with("cache/crate-1.0.0/Cargo.toml", vec![b'y'; 1000]);
        tree.file_with("cache/other-2.0.0/src/lib.rs", vec![b'z'; 2000]);
        let target = cache_target(&tree, "cache", CleanGranularity::Children);
        let lock = lock_against_deletion(&held);

        let summary = clean(vec![target], &forced_options(KeepExecutables::None));
        drop(lock);

        assert_eq!(tree.files(), ["cache/crate-1.0.0/src/lib.rs"]);
        assert_eq!(summary.freed_bytes, 3000);
        assert_eq!(summary.cleaned_targets, 1);
        assert_eq!(summary.errors.len(), 1, "{:?}", summary.errors);
        assert_eq!(summary.errors[0].path, held);
    }

    #[test]
    fn many_files_held_open_are_reported_up_to_a_limit() {
        let tree = TempTree::new();
        let held_count = MAX_REPORTED_LEFTOVERS + 3;
        let locks: Vec<fs::File> = (0..held_count)
            .map(|index| lock_against_deletion(&tree.file_with(&format!("cache/held-{index:02}.bin"), vec![b'x'; 100])))
            .collect();
        tree.file_with("cache/free.bin", vec![b'y'; 1000]);

        let summary = clean(
            vec![cache_target(&tree, "cache", CleanGranularity::Whole)],
            &forced_options(KeepExecutables::None),
        );
        drop(locks);

        assert_eq!(summary.freed_bytes, 1000);
        assert_eq!(summary.cleaned_targets, 1);
        assert_eq!(summary.errors.len(), MAX_REPORTED_LEFTOVERS + 1, "{:?}", summary.errors);
        let last = summary.errors.last().unwrap();
        assert_eq!(last.path, tree.join("cache"));
        assert!(last.message.contains("3 more"), "{}", last.message);
    }
}

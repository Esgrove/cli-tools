//! Recursive Rust and `CMake` project detection, target collection, and overlap deduplication.
//!
//! Walks project roots, configured `scan_roots`,
//! and explicit command line paths in a single pass bounded by `max_depth`
//! while skipping version control, dependency, virtual environment, system, and read-only directories.
//! Combines discovered project build directories with repository custom paths
//! and platform-specific global cache targets, then deduplicates canonical paths
//! and removes nested overlaps so no bytes are double-counted or deleted twice.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cli_tools_common::{is_read_only_filesystem, is_system_directory_path};
use rayon::prelude::*;

use super::config::{
    CleanGranularity, CleanOptions, CleanTarget, CleanTargetCategory, CleanTargetScope, normalize_for_safety,
    validate_safe_target_path,
};
use super::defaults::{PlatformEnv, default_global_targets_for};
use super::dir_scan::run_in_scan_pool;
use crate::platform::Platform;

/// Files that Cargo writes to the top of every target directory.
const CARGO_OUTPUT_MARKERS: [&str; 2] = ["CACHEDIR.TAG", ".rustc_info.json"];

/// Directory names skipped during recursive project discovery.
const PRUNED_DIRECTORY_NAMES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".venv",
    "__pycache__",
    "node_modules",
    "vendor",
    "venv",
];

/// Diagnostic record for a skipped directory or target, displayed with `--verbose`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedTarget {
    /// Human-readable label of the skipped directory or target.
    pub label: String,
    /// Path of the skipped directory or target.
    pub path: PathBuf,
    /// Reason the target was skipped.
    pub reason: SkipReason,
}

/// Result of target discovery before parallel size and age scanning.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DiscoveryResult {
    /// Deduplicated, non-overlapping existing targets ready to scan.
    pub targets: Vec<CleanTarget>,
    /// Directories or targets skipped during discovery.
    pub skipped: Vec<SkippedTarget>,
}

/// Shared read-only configuration threaded through recursive parallel discovery.
struct WalkContext<'walk> {
    options: &'walk CleanOptions,
    normalized_skips: &'walk [PathBuf],
}

/// Discovered targets and skipped directories collected by one parallel walk branch.
#[derive(Default)]
struct WalkOutput {
    targets: Vec<CleanTarget>,
    skipped: Vec<SkippedTarget>,
}

/// Marker files and candidate subdirectories observed during one `read_dir` pass.
#[derive(Default)]
struct DirInspection {
    has_cmake_cache: bool,
    has_cmake_files_dir: bool,
    has_cmake_lists: bool,
    has_git_entry: bool,
    has_cargo_toml: bool,
    has_cargo_dir: bool,
    has_real_target_dir: bool,
    candidate_subdir_names: Vec<OsString>,
}

/// Reason a candidate target or directory was skipped during discovery or scanning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// Target resides on a read-only filesystem.
    ReadOnlyFilesystem,
    /// Target contents are newer than the configured age threshold.
    NewerThanDays {
        /// Age threshold in days that excluded the target.
        days: u64,
    },
    /// Target reclaimable size is smaller than the configured minimum size.
    BelowMinSize {
        /// Measured reclaimable size in bytes.
        bytes: u64,
        /// Minimum byte threshold required.
        min_size: u64,
    },
    /// Target directory exists but contains no files.
    Empty,
    /// Directory with a `CMakeCache.txt` that holds sources too, or is not known to be only a build directory.
    InSourceBuild,
    /// Target path failed the dangerous-path safety check.
    UnsafePath(String),
    /// Target directory could not be read or queried.
    Unreadable(String),
}

impl WalkOutput {
    /// Merge another branch's discovered targets and skipped entries into `self`.
    fn merge(mut self, mut other: Self) -> Self {
        if self.targets.len() < other.targets.len() {
            std::mem::swap(&mut self.targets, &mut other.targets);
        }
        self.targets.extend(other.targets);
        if self.skipped.len() < other.skipped.len() {
            std::mem::swap(&mut self.skipped, &mut other.skipped);
        }
        self.skipped.extend(other.skipped);
        self
    }
}

/// Discover all applicable project and global clean targets for `options` from `current_dir`.
///
/// # Errors
///
/// Returns an error if an explicit path does not exist.
pub fn discover_targets(options: &CleanOptions, current_dir: &Path) -> Result<DiscoveryResult> {
    discover_targets_with_env(options, current_dir, Platform::current(), &PlatformEnv::from_process())
}

/// Discover all applicable targets using an explicit platform and [`PlatformEnv`].
///
/// # Errors
///
/// Returns an error if an explicit command line path does not exist.
pub fn discover_targets_with_env(
    options: &CleanOptions,
    current_dir: &Path,
    platform: Platform,
    platform_env: &PlatformEnv,
) -> Result<DiscoveryResult> {
    let mut raw_targets = Vec::new();
    let mut skipped = Vec::new();
    let normalized_skips: Vec<PathBuf> = options.skip.iter().map(|path| normalize_for_safety(path)).collect();

    if options.includes_project() {
        let search_roots = resolve_project_search_roots(options, current_dir)?;
        let walk_context = WalkContext {
            options,
            normalized_skips: &normalized_skips,
        };
        let walk_output = run_in_scan_pool(|| match search_roots.as_slice() {
            [] => WalkOutput::default(),
            [only] => walk_project_root(only, &walk_context),
            many => many
                .par_iter()
                .map(|root| walk_project_root(root, &walk_context))
                .reduce(WalkOutput::default, WalkOutput::merge),
        });
        raw_targets.extend(walk_output.targets);
        skipped.extend(walk_output.skipped);

        if options.explicit_paths.is_empty() {
            if let Some(project_root) = &options.project_root
                && let Some(redirected) =
                    detect_redirected_cargo_target(project_root, current_dir, options, platform_env)
                && !is_skipped_path(&redirected.path, &normalized_skips)
            {
                raw_targets.push(redirected);
            }
            raw_targets.extend(options.custom_repo_targets.iter().cloned());
        }
    }

    if options.includes_global() {
        raw_targets.extend(default_global_targets_for(
            platform,
            platform_env,
            &options.disable_defaults,
            options.days,
        ));
        raw_targets.extend(options.custom_user_targets.iter().cloned());
    }

    let targets = filter_and_deduplicate_targets(raw_targets, options, &mut skipped);
    skipped.sort_by(|left, right| left.path.cmp(&right.path).then_with(|| left.label.cmp(&right.label)));
    Ok(DiscoveryResult { targets, skipped })
}

/// Determine which directories to walk for Rust and `CMake` projects.
fn resolve_project_search_roots(options: &CleanOptions, current_dir: &Path) -> Result<Vec<PathBuf>> {
    if !options.explicit_paths.is_empty() {
        let mut roots = Vec::with_capacity(options.explicit_paths.len());
        for raw_path in &options.explicit_paths {
            let resolved = if raw_path.is_absolute() {
                raw_path.clone()
            } else {
                current_dir.join(raw_path)
            };
            if !resolved.exists() {
                anyhow::bail!("Path does not exist: {}", resolved.display());
            }
            roots.push(resolved);
        }
        return Ok(roots);
    }

    let mut roots = Vec::new();
    if let Some(project_root) = &options.project_root {
        roots.push(project_root.clone());
    }
    for root in &options.scan_roots {
        if root.is_dir() {
            roots.push(root.clone());
        }
    }
    if roots.is_empty() && current_dir.is_dir() {
        roots.push(current_dir.to_path_buf());
    }
    Ok(roots)
}

/// Walk `search_root` in parallel up to `options.max_depth` to locate Rust `target/` and `CMake` build dirs.
fn walk_project_root(search_root: &Path, context: &WalkContext<'_>) -> WalkOutput {
    if !search_root.is_dir() {
        return WalkOutput::default();
    }

    match is_read_only_filesystem(search_root) {
        Ok(true) => {
            return WalkOutput {
                targets: Vec::new(),
                skipped: vec![SkippedTarget {
                    label: path_label(search_root),
                    path: search_root.to_path_buf(),
                    reason: SkipReason::ReadOnlyFilesystem,
                }],
            };
        }
        Err(error) => {
            return WalkOutput {
                targets: Vec::new(),
                skipped: vec![SkippedTarget {
                    label: path_label(search_root),
                    path: search_root.to_path_buf(),
                    reason: SkipReason::Unreadable(error.to_string()),
                }],
            };
        }
        Ok(false) => {}
    }

    let canonical_root = (!context.normalized_skips.is_empty()).then(|| normalize_for_safety(search_root));
    walk_project_dir(search_root, canonical_root.as_deref(), 0, &[], context)
}

/// Inspect `directory` in a single `read_dir` pass and recursively walk surviving subdirectories in parallel.
fn walk_project_dir(
    directory: &Path,
    canonical_dir: Option<&Path>,
    depth: usize,
    pruned_descendants: &[PathBuf],
    context: &WalkContext<'_>,
) -> WalkOutput {
    let mut output = WalkOutput::default();
    let descend = depth < context.options.max_depth;
    let Some(inspection) = inspect_directory_entries(directory, descend, &mut output.skipped) else {
        return output;
    };

    // Check for a `CMake` build directory first so we prune descending into build trees immediately.
    if inspection.has_cmake_cache {
        let is_build_directory = !inspection.has_cmake_lists
            && !inspection.has_git_entry
            && inspection.has_cmake_files_dir
            && has_outside_cmake_source(directory);
        if is_build_directory {
            output.targets.push(cmake_target(directory, context.options));
            return output;
        }
        output.skipped.push(SkippedTarget {
            label: format!("CMake build ({})", path_label(directory)),
            path: directory.to_path_buf(),
            reason: SkipReason::InSourceBuild,
        });
    }

    // Check for a Rust Cargo project paired with a real (non-symlink) `target/` directory.
    let mut skip_target_child = false;
    let mut local_pruned: Vec<PathBuf> = Vec::new();
    if inspection.has_cargo_toml {
        if inspection.has_real_target_dir {
            let target_dir = directory.join("target");
            let target_skipped = canonical_dir
                .is_some_and(|canon| is_canonical_skipped(&canon.join("target"), context.normalized_skips));
            if !target_skipped {
                output
                    .targets
                    .push(rust_target(directory, &target_dir, context.options));
            }
            skip_target_child = true;
        }
        if inspection.has_cargo_dir
            && let Some(config_target) = detect_cargo_config_target_dir(directory)
            && is_cargo_target_directory(&config_target)
            && !is_skipped_path(&config_target, context.normalized_skips)
        {
            output
                .targets
                .push(rust_target(directory, &config_target, context.options));
            local_pruned.push(config_target);
        }
    }

    if !descend || inspection.candidate_subdir_names.is_empty() {
        return output;
    }

    let subdirs = filter_child_subdirs(
        directory,
        canonical_dir,
        inspection.candidate_subdir_names,
        skip_target_child,
        pruned_descendants,
        &local_pruned,
        context.normalized_skips,
    );
    let next_pruned: Vec<PathBuf> = if pruned_descendants.is_empty() && local_pruned.is_empty() {
        Vec::new()
    } else {
        pruned_descendants
            .iter()
            .chain(local_pruned.iter())
            .filter(|pruned| pruned.starts_with(directory))
            .cloned()
            .collect()
    };

    match subdirs.as_slice() {
        [] => output,
        [(only_path, only_canonical)] => output.merge(walk_project_dir(
            only_path,
            only_canonical.as_deref(),
            depth + 1,
            &next_pruned,
            context,
        )),
        _ => {
            let child_output = subdirs
                .into_par_iter()
                .map(|(child_path, child_canonical)| {
                    walk_project_dir(
                        &child_path,
                        child_canonical.as_deref(),
                        depth + 1,
                        &next_pruned,
                        context,
                    )
                })
                .reduce(WalkOutput::default, WalkOutput::merge);
            output.merge(child_output)
        }
    }
}

/// Read `directory` once to detect project markers and collect candidate child subdirectories.
fn inspect_directory_entries(
    directory: &Path,
    descend: bool,
    skipped: &mut Vec<SkippedTarget>,
) -> Option<DirInspection> {
    let read_dir = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            skipped.push(SkippedTarget {
                label: path_label(directory),
                path: directory.to_path_buf(),
                reason: SkipReason::Unreadable(error.to_string()),
            });
            return None;
        }
    };

    let mut inspection = DirInspection::default();
    for entry_result in read_dir {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(error) => {
                skipped.push(SkippedTarget {
                    label: path_label(directory),
                    path: directory.to_path_buf(),
                    reason: SkipReason::Unreadable(error.to_string()),
                });
                continue;
            }
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();

        if let Some(name_str) = name.to_str() {
            match name_str {
                "CMakeCache.txt" => {
                    inspection.has_cmake_cache =
                        file_type.is_file() || (file_type.is_symlink() && entry.path().is_file());
                    continue;
                }
                "CMakeLists.txt" => {
                    inspection.has_cmake_lists =
                        file_type.is_file() || (file_type.is_symlink() && entry.path().is_file());
                    continue;
                }
                ".git" => {
                    inspection.has_git_entry = !file_type.is_symlink() || entry.path().exists();
                    continue;
                }
                "Cargo.toml" => {
                    inspection.has_cargo_toml =
                        file_type.is_file() || (file_type.is_symlink() && entry.path().is_file());
                    continue;
                }
                ".cargo" => {
                    inspection.has_cargo_dir = true;
                }
                "CMakeFiles" if file_type.is_dir() => {
                    inspection.has_cmake_files_dir = true;
                }
                "target" if file_type.is_dir() => {
                    inspection.has_real_target_dir = true;
                }
                _ => {}
            }

            if !file_type.is_dir() || !descend || PRUNED_DIRECTORY_NAMES.contains(&name_str) {
                continue;
            }
        } else if !file_type.is_dir() || !descend {
            continue;
        }

        if is_system_directory_path(Path::new(&name)) {
            continue;
        }
        inspection.candidate_subdir_names.push(name);
    }

    Some(inspection)
}

/// Filter candidate child subdirectory names against detected build directories and configured skip paths.
fn filter_child_subdirs(
    directory: &Path,
    canonical_dir: Option<&Path>,
    candidate_names: Vec<OsString>,
    skip_target_child: bool,
    pruned_descendants: &[PathBuf],
    local_pruned: &[PathBuf],
    normalized_skips: &[PathBuf],
) -> Vec<(PathBuf, Option<PathBuf>)> {
    let mut subdirs = Vec::with_capacity(candidate_names.len());
    for name in candidate_names {
        if skip_target_child && name == "target" {
            continue;
        }
        let child_path = directory.join(&name);
        if pruned_descendants.iter().any(|pruned| pruned == &child_path)
            || local_pruned.iter().any(|pruned| pruned == &child_path)
        {
            continue;
        }
        let child_canonical = canonical_dir.map(|canon| canon.join(&name));
        if child_canonical
            .as_deref()
            .is_some_and(|canon| is_canonical_skipped(canon, normalized_skips))
        {
            continue;
        }
        subdirs.push((child_path, child_canonical));
    }
    subdirs
}

/// Detect `CARGO_TARGET_DIR` or `.cargo/config.toml` `build.target-dir` for the active project root.
///
/// Relative `CARGO_TARGET_DIR` values resolve against the invocation directory (`current_dir`),
/// matching Cargo, whereas relative `build.target-dir` values in `.cargo/config.toml`
/// resolve against `project_root`.
/// A directory without Cargo output is not returned, since a shared or mistyped path must never be deleted.
fn detect_redirected_cargo_target(
    project_root: &Path,
    current_dir: &Path,
    options: &CleanOptions,
    platform_env: &PlatformEnv,
) -> Option<CleanTarget> {
    if !project_root.join("Cargo.toml").is_file() {
        return None;
    }
    let resolved = if let Some(env_dir) = platform_env
        .var("CARGO_TARGET_DIR")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        if env_dir.is_absolute() {
            env_dir
        } else {
            current_dir.join(env_dir)
        }
    } else {
        detect_cargo_config_target_dir(project_root)?
    };
    is_cargo_target_directory(&resolved).then(|| rust_target(project_root, &resolved, options))
}

/// Read `build.target-dir` from `.cargo/config.toml` or `.cargo/config` inside `project_root`, if configured.
fn detect_cargo_config_target_dir(project_root: &Path) -> Option<PathBuf> {
    let candidates = [
        project_root.join(".cargo").join("config.toml"),
        project_root.join(".cargo").join("config"),
    ];
    for candidate in candidates {
        let Ok(content) = fs::read_to_string(&candidate) else {
            continue;
        };
        let Ok(parsed) = toml::from_str::<toml::Value>(&content) else {
            continue;
        };
        if let Some(target_dir) = parsed
            .get("build")
            .and_then(|build| build.get("target-dir"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let path = PathBuf::from(target_dir);
            return Some(if path.is_absolute() {
                path
            } else {
                project_root.join(path)
            });
        }
    }
    None
}

/// Filter targets for existence, safety, target filters, canonical duplicates, and nested overlaps.
fn filter_and_deduplicate_targets(
    raw_targets: Vec<CleanTarget>,
    options: &CleanOptions,
    skipped: &mut Vec<SkippedTarget>,
) -> Vec<CleanTarget> {
    let mut by_canonical: BTreeMap<PathBuf, CleanTarget> = BTreeMap::new();

    for target in raw_targets {
        if !options.target_filters.is_empty()
            && !options
                .target_filters
                .iter()
                .any(|filter| target.matches_filter(filter))
        {
            continue;
        }
        if !is_real_directory(&target.path) {
            continue;
        }
        if let Err(error) = validate_safe_target_path(&target.path, target.project_root.as_deref()) {
            skipped.push(SkippedTarget {
                label: target.label,
                path: target.path,
                reason: SkipReason::UnsafePath(error.to_string()),
            });
            continue;
        }
        let canonical = dunce::canonicalize(&target.path).unwrap_or_else(|_| target.path.clone());
        by_canonical.entry(canonical).or_insert(target);
    }

    // Remove targets whose canonical path is strictly inside another target's canonical path.
    let canonical_paths: Vec<PathBuf> = by_canonical.keys().cloned().collect();
    let mut kept = Vec::with_capacity(by_canonical.len());
    for (canonical, target) in by_canonical {
        let nested_under_other = canonical_paths
            .iter()
            .any(|other| other != &canonical && canonical.starts_with(other));
        if !nested_under_other {
            kept.push(target);
        }
    }
    kept
}

/// Construct a [`CleanTarget`] for a Rust project's `target/` directory.
fn rust_target(project_root: &Path, target_dir: &Path, options: &CleanOptions) -> CleanTarget {
    let project_name = path_label(project_root);
    CleanTarget {
        id: format!("rust-{}", slugify_component(&project_name)),
        alias: Some("rust".to_owned()),
        label: format!("{project_name} (Rust target)"),
        category: CleanTargetCategory::Rust,
        scope: CleanTargetScope::Project,
        path: target_dir.to_path_buf(),
        project_root: Some(project_root.to_path_buf()),
        granularity: CleanGranularity::Whole,
        days: options.days,
        keep_empty_dir: options.keep_empty_dir,
    }
}

/// Construct a [`CleanTarget`] for an out-of-source `CMake` build directory.
fn cmake_target(build_dir: &Path, options: &CleanOptions) -> CleanTarget {
    let parent_name = build_dir.parent().map(path_label).filter(|name| !name.is_empty());
    let dir_name = path_label(build_dir);
    let label = parent_name.map_or_else(
        || format!("{dir_name} (CMake build)"),
        |parent| format!("{parent}/{dir_name} (CMake build)"),
    );
    CleanTarget {
        id: format!("cmake-{}", slugify_component(&dir_name)),
        alias: Some("cmake".to_owned()),
        label,
        category: CleanTargetCategory::Cmake,
        scope: CleanTargetScope::Project,
        path: build_dir.to_path_buf(),
        project_root: build_dir.parent().map(Path::to_path_buf),
        granularity: CleanGranularity::Whole,
        days: options.days,
        keep_empty_dir: options.keep_empty_dir,
    }
}

/// Whether the `CMakeCache.txt` in `build_dir` records a source directory outside `build_dir`.
///
/// Running `cmake` by mistake leaves a cache in a source directory, which must never be deleted.
/// A cache that cannot be read or names no source directory counts as such a directory.
fn has_outside_cmake_source(build_dir: &Path) -> bool {
    let Ok(bytes) = fs::read(build_dir.join("CMakeCache.txt")) else {
        return false;
    };
    let cache = String::from_utf8_lossy(&bytes);
    let Some(source) = cmake_cache_path(&cache, "CMAKE_HOME_DIRECTORY") else {
        return false;
    };
    // A build that was moved with its sources still names the old location of both.
    if cmake_cache_path(&cache, "CMAKE_CACHEFILE_DIR").is_some_and(|recorded| source.starts_with(recorded)) {
        return false;
    }
    let canonical = |path: &Path| dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    !canonical(source).starts_with(canonical(build_dir))
}

/// Read the path stored under `key` in the text of a `CMakeCache.txt`, whose lines are `KEY:TYPE=VALUE`.
fn cmake_cache_path<'cache>(cache: &'cache str, key: &str) -> Option<&'cache Path> {
    cache
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':')?.split_once('='))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
        .map(Path::new)
}

/// Whether `directory` is a real directory with one of the files that Cargo writes to every target directory.
fn is_cargo_target_directory(directory: &Path) -> bool {
    is_real_directory(directory)
        && CARGO_OUTPUT_MARKERS
            .iter()
            .any(|marker| directory.join(marker).is_file())
}

/// Whether `path` exists on disk as a real directory rather than a symlink or file.
fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Whether an already-canonical `path` matches or lies beneath any configured skip path.
fn is_canonical_skipped(canonical_path: &Path, normalized_skips: &[PathBuf]) -> bool {
    normalized_skips.iter().any(|skip| canonical_path.starts_with(skip))
}

/// Whether `path` matches or lies beneath any configured skip path.
fn is_skipped_path(path: &Path, normalized_skips: &[PathBuf]) -> bool {
    if normalized_skips.is_empty() {
        return false;
    }
    let normalized = normalize_for_safety(path);
    is_canonical_skipped(&normalized, normalized_skips)
}

/// Human-readable final component label for `path`.
fn path_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Turn a path component into a lowercase dash-separated ID fragment.
fn slugify_component(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    let mut last_dash = true;
    for character in text.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "project".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod test_detectors {
    use std::collections::BTreeSet;

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::clean::config::{CliCleanOverrides, RepoCleanConfig, UserCleanConfig};

    fn project_only_options(project_root: Option<&Path>, cli: CliCleanOverrides) -> CleanOptions {
        let mut cli = cli;
        cli.project_only = true;
        CleanOptions::resolve(
            &cli,
            None,
            &UserCleanConfig::default(),
            project_root,
            Platform::MacOs,
            false,
        )
        .unwrap()
    }

    #[test]
    fn detects_nested_rust_workspaces_and_does_not_descend_into_target() {
        let tree = TempTree::new();
        tree.file_with("Cargo.toml", "[workspace]\nmembers = []\n");
        tree.file_with("target/debug/app", "bin");
        tree.file_with("target/package/nested/Cargo.toml", "[package]\nname = 'x'\n");
        tree.file_with(
            "target/package/nested/target/debug/out",
            "should not be detected separately",
        );
        tree.file_with("fuzz/Cargo.toml", "[package]\nname = 'fuzz'\n");
        tree.file_with("fuzz/target/debug/fuzzer", "bin");

        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery =
            discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default()).unwrap();
        let canonical_paths: BTreeSet<PathBuf> = discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();

        assert_eq!(
            canonical_paths,
            BTreeSet::from([
                dunce::canonicalize(tree.join("target")).unwrap(),
                dunce::canonicalize(tree.join("fuzz/target")).unwrap(),
            ])
        );
    }

    #[test]
    fn detects_redirected_cargo_target_from_config_and_env() {
        let tree = TempTree::new();
        tree.file_with("Cargo.toml", "[package]\nname = 'demo'\n");
        tree.file_with(".cargo/config.toml", "[build]\ntarget-dir = 'custom-target'\n");
        tree.file_with("custom-target/debug/demo", "bin");
        tree.file("custom-target/CACHEDIR.TAG");
        tree.file_with("env-target/debug/demo", "bin");
        tree.file("env-target/CACHEDIR.TAG");

        let env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("env-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery = discover_targets_with_env(&options, tree.path(), Platform::MacOs, &env).unwrap();
        let paths: BTreeSet<PathBuf> = discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();

        assert!(paths.contains(&dunce::canonicalize(tree.join("custom-target")).unwrap()));
        assert!(paths.contains(&dunce::canonicalize(tree.join("env-target")).unwrap()));
    }

    /// Write the cache and the `CMakeFiles` directory of a configured build,
    /// where `source` is the source directory it records.
    fn configure_cmake(tree: &TempTree, build: &str, source: &Path) {
        tree.dir(&format!("{build}/CMakeFiles"));
        tree.file_with(
            &format!("{build}/CMakeCache.txt"),
            format!(
                "# This is the CMakeCache file.\nCMAKE_BUILD_TYPE:STRING=Release\n\
                 CMAKE_CACHEFILE_DIR:INTERNAL={}\nCMAKE_HOME_DIRECTORY:INTERNAL={}\n",
                tree.join(build).to_string_lossy().replace('\\', "/"),
                source.to_string_lossy().replace('\\', "/"),
            ),
        );
    }

    /// The paths of the discovered targets, relative to `tree`.
    fn discovered_paths(tree: &TempTree) -> Vec<PathBuf> {
        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default())
            .unwrap()
            .targets
            .iter()
            .map(|target| target.path.strip_prefix(tree.path()).unwrap().to_path_buf())
            .collect()
    }

    #[test]
    fn a_configured_target_directory_without_cargo_output_is_not_a_target() {
        let tree = TempTree::new();
        tree.file_with("repo/Cargo.toml", "[package]\nname = 'demo'\n");
        tree.file_with("repo/.cargo/config.toml", "[build]\ntarget-dir = '../shared'\n");
        tree.file_with("shared/thesis.txt", "text");
        let repo = tree.join("repo");
        let options = project_only_options(Some(&repo), CliCleanOverrides::default());
        let env = PlatformEnv {
            vars: BTreeMap::from([("CARGO_TARGET_DIR".to_owned(), "../shared".to_owned())]),
            ..PlatformEnv::default()
        };
        let target_count = |env: &PlatformEnv| {
            let discovery = discover_targets_with_env(&options, &repo, Platform::MacOs, env).unwrap();
            discovery.targets.len()
        };
        assert_eq!(target_count(&PlatformEnv::default()), 0);
        assert_eq!(target_count(&env), 0);

        tree.file("shared/.rustc_info.json");
        assert_eq!(target_count(&PlatformEnv::default()), 1);
        assert_eq!(target_count(&env), 1);
    }

    #[test]
    fn a_source_directory_with_a_stray_cmake_cache_is_not_a_target() {
        let tree = TempTree::with_entries(&[".git/"]);
        tree.file_with("sub/src/main.cpp", "int main() {}\n");
        tree.file_with("sub/native/CMakeLists.txt", "project(native)\n");
        configure_cmake(&tree, "sub", &tree.join("sub/native"));
        assert_eq!(discovered_paths(&tree), Vec::<PathBuf>::new());

        // The directory that ran "cmake ." names itself.
        configure_cmake(&tree, "sub", &tree.join("sub"));
        assert_eq!(discovered_paths(&tree), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_cmake_cache_without_a_source_directory_or_build_files_is_not_a_target() {
        let tree = TempTree::new();
        tree.dir("no-key/CMakeFiles");
        tree.file_with("no-key/CMakeCache.txt", "CMAKE_BUILD_TYPE:STRING=Release\n");
        tree.dir("empty-key/CMakeFiles");
        tree.file_with("empty-key/CMakeCache.txt", "CMAKE_HOME_DIRECTORY:INTERNAL=\n");
        configure_cmake(&tree, "no-files", &tree.join("app"));
        std::fs::remove_dir(tree.join("no-files/CMakeFiles")).unwrap();
        assert_eq!(discovered_paths(&tree), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_moved_in_source_build_is_not_a_target_and_a_build_of_a_moved_source_is() {
        let tree = TempTree::new();
        tree.dir("moved/CMakeFiles");
        tree.file_with(
            "moved/CMakeCache.txt",
            "CMAKE_CACHEFILE_DIR:INTERNAL=/old/place\nCMAKE_HOME_DIRECTORY:INTERNAL=/old/place/native\n",
        );
        configure_cmake(&tree, "app/build", &tree.join("missing"));
        assert_eq!(discovered_paths(&tree), vec![Path::new("app").join("build")]);
    }

    #[test]
    fn detects_out_of_source_cmake_and_skips_in_source_builds() {
        let tree = TempTree::new();
        tree.file_with("cpp-app/CMakeLists.txt", "project(app)\n");
        configure_cmake(&tree, "cpp-app/build", &tree.join("cpp-app"));
        tree.file_with("cpp-app/build/app.o", "obj");
        tree.file_with("in-source/CMakeLists.txt", "project(bad)\n");
        tree.file_with("in-source/CMakeCache.txt", "CMAKE_BUILD_TYPE:STRING=Debug\n");

        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery =
            discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default()).unwrap();

        assert_eq!(discovery.targets.len(), 1);
        assert_eq!(discovery.targets[0].category, CleanTargetCategory::Cmake);
        assert_eq!(
            dunce::canonicalize(&discovery.targets[0].path).unwrap(),
            dunce::canonicalize(tree.join("cpp-app/build")).unwrap()
        );
        assert!(
            discovery
                .skipped
                .iter()
                .any(|entry| matches!(entry.reason, SkipReason::InSourceBuild))
        );
    }

    #[test]
    fn respects_skip_paths_max_depth_and_overlap_deduplication() {
        let tree = TempTree::new();
        tree.file_with("kept/Cargo.toml", "[package]\nname = 'kept'\n");
        tree.file_with("kept/target/debug/out", "data");
        tree.file_with("ignored/Cargo.toml", "[package]\nname = 'ignored'\n");
        tree.file_with("ignored/target/debug/out", "data");
        tree.file_with("a/b/c/deep/Cargo.toml", "[package]\nname = 'deep'\n");
        tree.file_with("a/b/c/deep/target/debug/out", "data");

        let repo: RepoCleanConfig = toml::from_str(
            r#"
            [[paths]]
            name = "Nested target debug"
            path = "kept/target/debug"
            "#,
        )
        .unwrap();
        let user: UserCleanConfig = toml::from_str("max_depth = 3\n").unwrap();
        let cli = CliCleanOverrides {
            project_only: true,
            skip: vec![tree.join("ignored")],
            ..CliCleanOverrides::default()
        };
        let options =
            CleanOptions::resolve(&cli, Some(&repo), &user, Some(tree.path()), Platform::MacOs, false).unwrap();
        let discovery =
            discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default()).unwrap();

        assert_eq!(discovery.targets.len(), 1);
        assert_eq!(
            dunce::canonicalize(&discovery.targets[0].path).unwrap(),
            dunce::canonicalize(tree.join("kept/target")).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinked_target_directories() {
        let tree = TempTree::new();
        tree.file_with("real/out", "data");
        tree.file_with("proj/Cargo.toml", "[package]\nname = 'proj'\n");
        assert!(cli_tools_common::test_support::create_symlink(
            &tree.join("real"),
            &tree.join("proj/target")
        ));

        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery =
            discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default()).unwrap();
        assert_eq!(discovery.targets, [] as [CleanTarget; 0]);
    }

    #[cfg(windows)]
    #[test]
    fn skips_a_target_directory_that_is_a_junction() {
        let tree = TempTree::new();
        tree.file_with("real/out", "data");
        tree.file_with("proj/Cargo.toml", "[package]\nname = 'proj'\n");
        cli_tools_common::test_support::create_junction(&tree.join("real"), &tree.join("proj/target"));

        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery =
            discover_targets_with_env(&options, tree.path(), Platform::Windows, &PlatformEnv::default()).unwrap();

        assert_eq!(discovery.targets, [] as [CleanTarget; 0]);
    }

    #[test]
    fn explicit_paths_do_not_include_cwd_repo_custom_paths_or_redirected_targets() {
        let tree = TempTree::new();
        tree.file_with("repo-a/Cargo.toml", "[package]\nname = 'a'\n");
        tree.file_with("repo-a/.cargo/config.toml", "[build]\ntarget-dir = 'custom-target'\n");
        tree.file_with("repo-a/custom-target/debug/bin", "bin");
        tree.file("repo-a/custom-target/CACHEDIR.TAG");
        tree.file_with("repo-a/env-target/debug/bin", "bin");
        tree.file("repo-a/env-target/CACHEDIR.TAG");
        tree.file_with("repo-a/repo-a-cache/data.bin", "cache");
        tree.file_with("repo-b/Cargo.toml", "[package]\nname = 'b'\n");
        tree.file_with("repo-b/target/debug/bin", "bin");

        let repo: RepoCleanConfig = toml::from_str(
            r#"
            [[paths]]
            name = "Repo A Cache"
            path = "repo-a-cache"
            "#,
        )
        .unwrap();
        let env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("repo-a/env-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let cli = CliCleanOverrides {
            paths: vec![tree.join("repo-b")],
            ..CliCleanOverrides::default()
        };
        let options = CleanOptions::resolve(
            &cli,
            Some(&repo),
            &UserCleanConfig::default(),
            Some(&tree.join("repo-a")),
            Platform::MacOs,
            false,
        )
        .unwrap();
        let discovery = discover_targets_with_env(&options, &tree.join("repo-a"), Platform::MacOs, &env).unwrap();
        let canonical_paths: Vec<PathBuf> = discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();

        assert_eq!(
            canonical_paths,
            vec![dunce::canonicalize(tree.join("repo-b/target")).unwrap()]
        );
    }

    #[test]
    fn skip_excludes_redirected_cargo_target_from_config_and_env() {
        let tree = TempTree::new();
        tree.file_with("Cargo.toml", "[package]\nname = 'demo'\n");
        tree.file_with(".cargo/config.toml", "[build]\ntarget-dir = 'custom-target'\n");
        tree.file_with("custom-target/debug/demo", "bin");
        tree.file("custom-target/CACHEDIR.TAG");
        tree.file_with("env-target/debug/demo", "bin");
        tree.file("env-target/CACHEDIR.TAG");

        let cli = CliCleanOverrides {
            skip: vec![tree.join("custom-target"), tree.join("env-target")],
            ..CliCleanOverrides::default()
        };
        let options = project_only_options(Some(tree.path()), cli);

        let without_env =
            discover_targets_with_env(&options, tree.path(), Platform::MacOs, &PlatformEnv::default()).unwrap();
        assert_eq!(without_env.targets, [] as [CleanTarget; 0]);

        let with_env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("env-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let with_env_discovery = discover_targets_with_env(&options, tree.path(), Platform::MacOs, &with_env).unwrap();
        assert_eq!(with_env_discovery.targets, [] as [CleanTarget; 0]);
    }

    #[test]
    fn resolves_relative_cargo_target_dir_from_invocation_dir_and_config_from_project_root() {
        let tree = TempTree::new();
        tree.file_with("Cargo.toml", "[workspace]\nmembers = ['crates/app']\n");
        tree.file_with("crates/app/Cargo.toml", "[package]\nname = 'app'\nversion = '0.1.0'\n");
        tree.file_with("crates/app/src/main.rs", "fn main() {}\n");
        tree.file_with(".cargo/config.toml", "[build]\ntarget-dir = 'config-target'\n");
        tree.file_with("config-target/debug/app", "bin");
        tree.file("config-target/CACHEDIR.TAG");
        tree.file_with("abs-target/debug/app", "bin");
        tree.file("abs-target/CACHEDIR.TAG");

        let member_dir = tree.join("crates/app");
        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());

        // Relative CARGO_TARGET_DIR pointing at a nonexistent path under the member
        // dir must never match the workspace root's `crates/` source directory.
        let missing_relative_env = PlatformEnv {
            vars: BTreeMap::from([("CARGO_TARGET_DIR".to_owned(), "crates".to_owned())]),
            ..PlatformEnv::default()
        };
        let missing_discovery =
            discover_targets_with_env(&options, &member_dir, Platform::MacOs, &missing_relative_env).unwrap();
        let missing_paths: BTreeSet<PathBuf> = missing_discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();
        assert!(
            !missing_paths.contains(&dunce::canonicalize(tree.join("crates")).unwrap()),
            "relative CARGO_TARGET_DIR must not resolve against project_root: {missing_paths:?}"
        );

        // Once the invocation-relative target exists under the member dir, it is selected instead of root `crates/`.
        tree.file_with("crates/app/crates/debug/app", "bin");
        tree.file("crates/app/crates/CACHEDIR.TAG");
        let existing_discovery =
            discover_targets_with_env(&options, &member_dir, Platform::MacOs, &missing_relative_env).unwrap();
        let existing_paths: BTreeSet<PathBuf> = existing_discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();
        assert!(existing_paths.contains(&dunce::canonicalize(tree.join("crates/app/crates")).unwrap()));
        assert!(!existing_paths.contains(&dunce::canonicalize(tree.join("crates")).unwrap()));

        // Absolute CARGO_TARGET_DIR resolves to that exact directory regardless of invocation directory.
        let abs_env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("abs-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let abs_discovery = discover_targets_with_env(&options, &member_dir, Platform::MacOs, &abs_env).unwrap();
        let abs_paths: BTreeSet<PathBuf> = abs_discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();
        assert!(abs_paths.contains(&dunce::canonicalize(tree.join("abs-target")).unwrap()));

        // Config-only build.target-dir stays anchored to project_root even when invoked from a member directory.
        let config_only =
            discover_targets_with_env(&options, &member_dir, Platform::MacOs, &PlatformEnv::default()).unwrap();
        let config_paths: BTreeSet<PathBuf> = config_only
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();
        assert!(config_paths.contains(&dunce::canonicalize(tree.join("config-target")).unwrap()));
    }
}

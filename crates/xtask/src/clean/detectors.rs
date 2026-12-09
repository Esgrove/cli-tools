//! Recursive Rust and `CMake` project detection, target collection, and overlap deduplication.
//!
//! Walks project roots, configured `scan_roots`,
//! and explicit command line paths in a single pass bounded by `max_depth`
//! while skipping version control, dependency, virtual environment, system, and read-only directories.
//! Combines discovered project build directories with repository custom paths
//! and platform-specific global cache targets, then deduplicates canonical paths
//! and removes nested overlaps so no bytes are double-counted or deleted twice.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cli_tools_common::{is_read_only_filesystem, is_system_directory};
use walkdir::{DirEntry, WalkDir};

use super::config::{
    CleanGranularity, CleanOptions, CleanTarget, CleanTargetCategory, CleanTargetScope, normalize_for_safety,
    validate_safe_target_path,
};
use super::defaults::{PlatformEnv, default_global_targets_for};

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
    /// `CMake` build directory shares a directory with `CMakeLists.txt` or `.git`.
    InSourceBuild,
    /// Target path failed the dangerous-path safety check.
    UnsafePath(String),
    /// Target directory could not be read or queried.
    Unreadable(String),
}

/// Discover all applicable project and global clean targets for `options` from `current_dir`.
///
/// # Errors
///
/// Returns an error if an explicit path does not exist.
pub fn discover_targets(options: &CleanOptions, current_dir: &Path) -> Result<DiscoveryResult> {
    discover_targets_with_env(
        options,
        current_dir,
        crate::runner::current_os(),
        &PlatformEnv::from_process(),
    )
}

/// Discover all applicable targets using an explicit operating system name and [`PlatformEnv`].
///
/// # Errors
///
/// Returns an error if an explicit command line path does not exist.
pub fn discover_targets_with_env(
    options: &CleanOptions,
    current_dir: &Path,
    current_os: &str,
    platform_env: &PlatformEnv,
) -> Result<DiscoveryResult> {
    let mut raw_targets = Vec::new();
    let mut skipped = Vec::new();
    let normalized_skips: Vec<PathBuf> = options.skip.iter().map(|path| normalize_for_safety(path)).collect();

    if options.includes_project() {
        let search_roots = resolve_project_search_roots(options, current_dir)?;
        for root in &search_roots {
            walk_project_root(root, options, &normalized_skips, &mut raw_targets, &mut skipped);
        }
        if options.explicit_paths.is_empty() {
            if let Some(project_root) = &options.project_root
                && let Some(redirected) = detect_redirected_cargo_target(project_root, options, platform_env)
                && !is_skipped_path(&redirected.path, &normalized_skips)
            {
                raw_targets.push(redirected);
            }
            raw_targets.extend(options.custom_repo_targets.iter().cloned());
        }
    }

    if options.includes_global() {
        raw_targets.extend(default_global_targets_for(
            current_os,
            platform_env,
            &options.disable_defaults,
            options.days,
        ));
        raw_targets.extend(options.custom_user_targets.iter().cloned());
    }

    let targets = filter_and_deduplicate_targets(raw_targets, options, &mut skipped);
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

/// Walk `search_root` in a single pass up to `options.max_depth` to locate Rust `target/` and `CMake` build dirs.
fn walk_project_root(
    search_root: &Path,
    options: &CleanOptions,
    normalized_skips: &[PathBuf],
    targets: &mut Vec<CleanTarget>,
    skipped: &mut Vec<SkippedTarget>,
) {
    if !search_root.is_dir() {
        return;
    }

    let mut known_build_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut iterator = WalkDir::new(search_root)
        .max_depth(options.max_depth)
        .follow_links(false)
        .into_iter();

    while let Some(next_entry) = iterator.next() {
        let entry = match next_entry {
            Ok(entry) => entry,
            Err(error) => {
                if let Some(path) = error.path() {
                    skipped.push(SkippedTarget {
                        label: path_label(path),
                        path: path.to_path_buf(),
                        reason: SkipReason::Unreadable(error.to_string()),
                    });
                }
                continue;
            }
        };

        if !entry.file_type().is_dir() {
            continue;
        }

        let directory = entry.path();
        if entry.depth() > 0 && should_prune_directory(&entry, normalized_skips, &known_build_dirs) {
            iterator.skip_current_dir();
            continue;
        }

        match is_read_only_filesystem(directory) {
            Ok(true) => {
                skipped.push(SkippedTarget {
                    label: path_label(directory),
                    path: directory.to_path_buf(),
                    reason: SkipReason::ReadOnlyFilesystem,
                });
                iterator.skip_current_dir();
                continue;
            }
            Err(error) => {
                skipped.push(SkippedTarget {
                    label: path_label(directory),
                    path: directory.to_path_buf(),
                    reason: SkipReason::Unreadable(error.to_string()),
                });
                iterator.skip_current_dir();
                continue;
            }
            Ok(false) => {}
        }

        // Check for a `CMake` build directory first so we prune descending into build trees immediately.
        if directory.join("CMakeCache.txt").is_file() {
            if is_in_source_cmake_build(directory) {
                skipped.push(SkippedTarget {
                    label: format!("CMake build ({})", path_label(directory)),
                    path: directory.to_path_buf(),
                    reason: SkipReason::InSourceBuild,
                });
            } else {
                targets.push(cmake_target(directory, options));
                known_build_dirs.insert(directory.to_path_buf());
                iterator.skip_current_dir();
                continue;
            }
        }

        // Check for a Rust Cargo project paired with a real (non-symlink) `target/` directory.
        if directory.join("Cargo.toml").is_file() {
            let target_dir = directory.join("target");
            if is_real_directory(&target_dir) && !is_skipped_path(&target_dir, normalized_skips) {
                targets.push(rust_target(directory, &target_dir, options));
                known_build_dirs.insert(target_dir);
            }
            if let Some(config_target) = detect_cargo_config_target_dir(directory)
                && is_real_directory(&config_target)
                && !is_skipped_path(&config_target, normalized_skips)
            {
                targets.push(rust_target(directory, &config_target, options));
                known_build_dirs.insert(config_target);
            }
        }
    }
}

/// Detect `CARGO_TARGET_DIR` or `.cargo/config.toml` `build.target-dir` for the active project root.
fn detect_redirected_cargo_target(
    project_root: &Path,
    options: &CleanOptions,
    platform_env: &PlatformEnv,
) -> Option<CleanTarget> {
    if !project_root.join("Cargo.toml").is_file() {
        return None;
    }
    let env_dir = platform_env
        .var("CARGO_TARGET_DIR")
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("CARGO_TARGET_DIR").ok())
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from);
    let target_dir = env_dir.or_else(|| detect_cargo_config_target_dir(project_root))?;
    let resolved = if target_dir.is_absolute() {
        target_dir
    } else {
        project_root.join(target_dir)
    };
    is_real_directory(&resolved).then(|| rust_target(project_root, &resolved, options))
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

/// Whether `directory` looks like an in-source `CMake` build that shares its folder with project sources.
fn is_in_source_cmake_build(directory: &Path) -> bool {
    directory.join("CMakeLists.txt").is_file() || directory.join(".git").exists()
}

/// Whether `path` exists on disk as a real directory rather than a symlink or file.
fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Whether recursive discovery should skip descending into `entry`.
fn should_prune_directory(
    entry: &DirEntry,
    normalized_skips: &[PathBuf],
    known_build_dirs: &BTreeSet<PathBuf>,
) -> bool {
    let path = entry.path();
    if known_build_dirs.contains(path) || is_system_directory(entry) {
        return true;
    }
    if entry
        .file_name()
        .to_str()
        .is_some_and(|name| PRUNED_DIRECTORY_NAMES.contains(&name))
    {
        return true;
    }
    is_skipped_path(path, normalized_skips)
}

/// Whether `path` matches or lies beneath any configured skip path.
fn is_skipped_path(path: &Path, normalized_skips: &[PathBuf]) -> bool {
    if normalized_skips.is_empty() {
        return false;
    }
    let normalized = normalize_for_safety(path);
    normalized_skips.iter().any(|skip| normalized.starts_with(skip))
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
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::clean::config::{CliCleanOverrides, RepoCleanConfig, UserCleanConfig};

    fn project_only_options(project_root: Option<&Path>, cli: CliCleanOverrides) -> CleanOptions {
        let mut cli = cli;
        cli.project_only = true;
        CleanOptions::resolve(&cli, None, &UserCleanConfig::default(), project_root, "macos", false).unwrap()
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
        let discovery = discover_targets_with_env(&options, tree.path(), "macos", &PlatformEnv::default()).unwrap();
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
        tree.file_with("env-target/debug/demo", "bin");

        let env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("env-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery = discover_targets_with_env(&options, tree.path(), "macos", &env).unwrap();
        let paths: BTreeSet<PathBuf> = discovery
            .targets
            .iter()
            .map(|target| dunce::canonicalize(&target.path).unwrap())
            .collect();

        assert!(paths.contains(&dunce::canonicalize(tree.join("custom-target")).unwrap()));
        assert!(paths.contains(&dunce::canonicalize(tree.join("env-target")).unwrap()));
    }

    #[test]
    fn detects_out_of_source_cmake_and_skips_in_source_builds() {
        let tree = TempTree::new();
        tree.file_with("cpp-app/CMakeLists.txt", "project(app)\n");
        tree.file_with("cpp-app/build/CMakeCache.txt", "CMAKE_BUILD_TYPE:STRING=Release\n");
        tree.file_with("cpp-app/build/app.o", "obj");
        tree.file_with("in-source/CMakeLists.txt", "project(bad)\n");
        tree.file_with("in-source/CMakeCache.txt", "CMAKE_BUILD_TYPE:STRING=Debug\n");

        let options = project_only_options(Some(tree.path()), CliCleanOverrides::default());
        let discovery = discover_targets_with_env(&options, tree.path(), "macos", &PlatformEnv::default()).unwrap();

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
        let options = CleanOptions::resolve(&cli, Some(&repo), &user, Some(tree.path()), "macos", false).unwrap();
        let discovery = discover_targets_with_env(&options, tree.path(), "macos", &PlatformEnv::default()).unwrap();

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
        let discovery = discover_targets_with_env(&options, tree.path(), "macos", &PlatformEnv::default()).unwrap();
        assert_eq!(discovery.targets, [] as [CleanTarget; 0]);
    }

    #[test]
    fn explicit_paths_do_not_include_cwd_repo_custom_paths_or_redirected_targets() {
        let tree = TempTree::new();
        tree.file_with("repo-a/Cargo.toml", "[package]\nname = 'a'\n");
        tree.file_with("repo-a/.cargo/config.toml", "[build]\ntarget-dir = 'custom-target'\n");
        tree.file_with("repo-a/custom-target/debug/bin", "bin");
        tree.file_with("repo-a/env-target/debug/bin", "bin");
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
            "macos",
            false,
        )
        .unwrap();
        let discovery = discover_targets_with_env(&options, &tree.join("repo-a"), "macos", &env).unwrap();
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
        tree.file_with("env-target/debug/demo", "bin");

        let cli = CliCleanOverrides {
            skip: vec![tree.join("custom-target"), tree.join("env-target")],
            ..CliCleanOverrides::default()
        };
        let options = project_only_options(Some(tree.path()), cli);

        let without_env = discover_targets_with_env(&options, tree.path(), "macos", &PlatformEnv::default()).unwrap();
        assert_eq!(without_env.targets, [] as [CleanTarget; 0]);

        let with_env = PlatformEnv {
            vars: BTreeMap::from([(
                "CARGO_TARGET_DIR".to_owned(),
                tree.join("env-target").to_string_lossy().into_owned(),
            )]),
            ..PlatformEnv::default()
        };
        let with_env_discovery = discover_targets_with_env(&options, tree.path(), "macos", &with_env).unwrap();
        assert_eq!(with_env_discovery.targets, [] as [CleanTarget; 0]);
    }
}

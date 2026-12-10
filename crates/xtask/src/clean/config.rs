//! Configuration types, path expansion, safety checks, and layered option resolution for `xtask clean`.
//!
//! Options layer with precedence `CLI > xtask.toml [clean] > ~/.config/cli-tools.toml [xtask.clean] > defaults`.
//! Custom user paths must resolve to absolute locations,
//! while custom repository paths resolve relative to the repository root.
//! Every target path is checked against dangerous system and home roots before scanning or deletion.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use cli_tools_common::{parse_size, without_verbatim_prefix};
use serde::Deserialize;

use crate::config::platform_matches;

/// Default maximum directory depth when recursively discovering Rust and `CMake` projects.
pub const DEFAULT_MAX_DEPTH: usize = 6;

/// Default age threshold in days when no user, repository, or CLI value is set.
pub const DEFAULT_DAYS: u64 = 3;

/// Supported platform names for custom path filtering.
const SUPPORTED_PLATFORMS: &[&str] = &["macos", "linux", "windows", "unix"];

/// Repository `[clean]` table in `xtask.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoCleanConfig {
    /// Merge the built-in `cache-check` and `cache-clean` tasks into this task file (default: true).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Keep caches modified within this many days.
    pub days: Option<u64>,
    /// Ignore targets smaller than this size, for example `"100MB"` or `"1GiB"`.
    pub min_size: Option<String>,
    /// Warn when total reclaimable size reaches or exceeds this threshold.
    pub warn_size: Option<String>,
    /// Warn when any single target reaches or exceeds this threshold.
    pub warn_target_size: Option<String>,
    /// Whether built-in repository clean and check tasks also inspect global caches.
    pub include_global: Option<bool>,
    /// Default global target IDs or categories to disable for this repository.
    #[serde(default)]
    pub disable_defaults: Vec<String>,
    /// Directory paths skipped during recursive discovery, resolved relative to the project root.
    #[serde(default)]
    pub skip: Vec<String>,
    /// Policy for preserving compiled Rust executables when cleaning `target/`.
    pub keep_executables: Option<KeepExecutables>,
    /// Keep empty target directories instead of removing the directory itself.
    pub keep_empty_dir: Option<bool>,
    /// Extra repository-specific build or cache directories to inspect and clean.
    #[serde(default)]
    pub paths: Vec<CustomCleanPath>,
}

/// User `[xtask.clean]` table in `~/.config/cli-tools.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserCleanConfig {
    /// Default age threshold in days.
    /// Caches newer than this are kept.
    pub days: Option<u64>,
    /// Default minimum target size threshold, for example `"100MB"`.
    pub min_size: Option<String>,
    /// Default total reclaimable size warning threshold, for example `"20GB"`.
    pub warn_size: Option<String>,
    /// Default single-target size warning threshold, for example `"5GB"`.
    pub warn_target_size: Option<String>,
    /// Default scope when running `xtask clean` without `-p` or `-g`.
    pub scope: Option<CleanScope>,
    /// Extra root directories to scan recursively for Rust and `CMake` projects.
    #[serde(default)]
    pub scan_roots: Vec<String>,
    /// Maximum directory depth when scanning for projects (default: 6).
    pub max_depth: Option<usize>,
    /// Directory paths skipped during recursive discovery.
    #[serde(default)]
    pub skip: Vec<String>,
    /// Built-in platform default target IDs or categories to disable globally.
    #[serde(default)]
    pub disable_defaults: Vec<String>,
    /// Default policy for preserving compiled Rust executables when cleaning `target/`.
    pub keep_executables: Option<KeepExecutables>,
    /// Keep empty target directories instead of removing the directory itself.
    pub keep_empty_dir: Option<bool>,
    /// Extra user-defined global cache paths to inspect and clean.
    #[serde(default)]
    pub paths: Vec<CustomCleanPath>,
}

/// One custom clean target entry in `[[clean.paths]]` or `[[xtask.clean.paths]]`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustomCleanPath {
    /// Optional target name and identifier.
    /// Defaults to the path's final component.
    pub name: Option<String>,
    /// Path to the cache or build directory.
    /// Supports `~` and `${ENV}` / `%ENV%` expansion.
    pub path: String,
    /// Optional per-target age override in days.
    pub days: Option<u64>,
    /// Granularity used when filtering by age and removing entries.
    pub granularity: Option<CleanGranularity>,
    /// Operating systems this path applies to (`macos`, `linux`, `windows`, `unix`), empty for all.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Keep the empty directory after deleting its contents.
    pub keep_empty_dir: Option<bool>,
}

/// Command line overrides passed from `xtask clean`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CliCleanOverrides {
    /// Report sizes and warnings without deleting anything.
    pub dry_run: bool,
    /// Delete without interactive confirmation prompts.
    pub force: bool,
    /// Override the age threshold in days.
    pub days: Option<u64>,
    /// Override the minimum target size in bytes.
    pub min_size: Option<u64>,
    /// Override the total reclaimable warning threshold in bytes.
    pub warn_size: Option<u64>,
    /// Limit cleaning to project targets only.
    pub project_only: bool,
    /// Limit cleaning to global targets only.
    pub global_only: bool,
    /// Limit cleaning to matching target IDs, aliases, or categories.
    pub targets: Vec<String>,
    /// Extra paths to skip during scanning.
    pub skip: Vec<PathBuf>,
    /// Only emit output when warning thresholds are exceeded.
    pub quiet: bool,
    /// Include skipped targets and diagnostic details in output.
    pub verbose: bool,
    /// Explicit paths passed as positional arguments.
    pub paths: Vec<PathBuf>,
}

/// A concrete discovered or configured cache target ready for scanning and cleanup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanTarget {
    /// Stable identifier used for filtering and disabling defaults, for example `"homebrew"`.
    pub id: String,
    /// Group alias matched alongside `id` and `category`, for example `"winget"` or `"cargo-registry"`.
    pub alias: Option<String>,
    /// Human-readable display label.
    pub label: String,
    /// Ecosystem category for grouping and filtering.
    pub category: CleanTargetCategory,
    /// Whether this target belongs to a project or to global machine caches.
    pub scope: CleanTargetScope,
    /// Filesystem path of the cache or build directory.
    pub path: PathBuf,
    /// Owning project root when this target is a project build directory.
    pub project_root: Option<PathBuf>,
    /// Granularity for age checks and deletion.
    pub granularity: CleanGranularity,
    /// Age threshold in days for this target.
    pub days: u64,
    /// Keep the directory itself when cleaning `Whole` targets.
    pub keep_empty_dir: bool,
}

/// Fully resolved cleanup options after layering CLI, repository, user, and built-in defaults.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CleanOptions {
    /// Check and report without modifying the filesystem.
    pub dry_run: bool,
    /// Skip interactive confirmation prompts.
    pub force: bool,
    /// Keep caches modified within this many days.
    pub days: u64,
    /// Skip targets whose reclaimable size is below this byte threshold.
    pub min_size: u64,
    /// Warn when total reclaimable size reaches or exceeds this byte threshold.
    pub warn_size: Option<u64>,
    /// Warn when any single target reaches or exceeds this byte threshold.
    pub warn_target_size: Option<u64>,
    /// Whether project targets, global targets, or both are included.
    pub scope: CleanScope,
    /// Active project root directory, when running inside a project.
    pub project_root: Option<PathBuf>,
    /// Additional roots configured in user config to scan recursively for projects.
    pub scan_roots: Vec<PathBuf>,
    /// Explicit paths supplied on the command line.
    pub explicit_paths: Vec<PathBuf>,
    /// Maximum recursion depth for project discovery.
    pub max_depth: usize,
    /// Paths to skip during scanning.
    pub skip: Vec<PathBuf>,
    /// Default target IDs or categories disabled by config.
    pub disable_defaults: BTreeSet<String>,
    /// Target ID, alias, or category filters from the CLI (empty means all).
    pub target_filters: BTreeSet<String>,
    /// Policy for keeping compiled Rust executables.
    pub keep_executables: KeepExecutables,
    /// Keep empty target directories instead of removing them.
    pub keep_empty_dir: bool,
    /// Validated custom targets from `xtask.toml [clean]`.
    pub custom_repo_targets: Vec<CleanTarget>,
    /// Validated custom targets from `~/.config/cli-tools.toml [xtask.clean]`.
    pub custom_user_targets: Vec<CleanTarget>,
    /// Only emit output when warnings trigger.
    pub quiet: bool,
    /// Include skipped targets and extra details.
    pub verbose: bool,
}

/// Windows system directories that are never cleaned.
#[cfg(any(windows, test))]
struct WindowsSystemDirectories {
    /// The Windows directory, protected together with everything inside it.
    system_root: PathBuf,
    /// Directories protected themselves, while paths inside them can be cleaned.
    protected: Vec<PathBuf>,
}

/// How age filtering and removal operate on a target directory.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CleanGranularity {
    /// Evaluate newest modification time across the entire directory and delete it as one unit.
    #[default]
    Whole,
    /// Evaluate and delete each immediate child entry independently based on its own age.
    Children,
    /// Walk files inside the directory, delete files older than the threshold, and prune empty subdirectories.
    Files,
}

/// Which category of targets a clean run inspects.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum CleanScope {
    /// Inspect both project build directories and global caches.
    #[default]
    All,
    /// Inspect only project build directories and repository custom paths.
    Project,
    /// Inspect only global caches and user custom paths.
    Global,
}

/// Whether compiled Rust binaries are preserved when cleaning a Rust `target/` directory.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum KeepExecutables {
    /// Remove the entire `target/` directory without preserving binaries.
    #[default]
    None,
    /// Copy compiled binaries into `<project>/executables/` before removing `target/`.
    Extract,
    /// Stage compiled binaries temporarily, remove `target/`, and restore them to their original profile paths.
    SameDir,
}

/// Whether a discovered target belongs to a project or to machine-wide caches.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum CleanTargetScope {
    /// Build artifacts belonging to a specific project or repository.
    Project,
    /// Machine-wide toolchain or package manager cache.
    Global,
}

/// Ecosystem category of a clean target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum CleanTargetCategory {
    /// Rust Cargo `target/` directory.
    Rust,
    /// `CMake` / C++ out-of-source build directory.
    Cmake,
    /// Xcode `DerivedData` or Xcode cache directory.
    Xcode,
    /// Go build cache directory.
    Go,
    /// Ccache compiler cache directory.
    Ccache,
    /// Cargo global registry cache or unpacked source directory.
    CargoRegistry,
    /// Package manager download cache (Homebrew, Scoop, `WinGet`).
    PackageManager,
    /// User- or repository-defined custom clean path.
    Custom,
}

impl Default for RepoCleanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            days: None,
            min_size: None,
            warn_size: None,
            warn_target_size: None,
            include_global: None,
            disable_defaults: Vec::new(),
            skip: Vec::new(),
            keep_executables: None,
            keep_empty_dir: None,
            paths: Vec::new(),
        }
    }
}

impl RepoCleanConfig {
    /// Validate configured size strings, platform names, and custom paths in `[clean]`.
    ///
    /// # Errors
    ///
    /// Returns an error if a size string cannot be parsed, a platform name is unknown,
    /// or a custom path is empty.
    pub fn validate(&self) -> Result<()> {
        validate_optional_size(self.min_size.as_deref(), "[clean].min_size")?;
        validate_optional_size(self.warn_size.as_deref(), "[clean].warn_size")?;
        validate_optional_size(self.warn_target_size.as_deref(), "[clean].warn_target_size")?;
        for (index, entry) in self.paths.iter().enumerate() {
            entry.validate(&format!("clean.paths[{index}]"), false)?;
        }
        Ok(())
    }
}

impl UserCleanConfig {
    /// Validate configured size strings, depth, platform names, and custom paths in `[xtask.clean]`.
    ///
    /// # Errors
    ///
    /// Returns an error if a size string is invalid, `max_depth` is zero, a platform name is unknown,
    /// or a custom global path is relative instead of absolute or anchored with `~` / an environment variable.
    pub fn validate(&self) -> Result<()> {
        validate_optional_size(self.min_size.as_deref(), "[xtask.clean].min_size")?;
        validate_optional_size(self.warn_size.as_deref(), "[xtask.clean].warn_size")?;
        validate_optional_size(self.warn_target_size.as_deref(), "[xtask.clean].warn_target_size")?;
        if self.max_depth == Some(0) {
            bail!("[xtask.clean].max_depth must be at least 1");
        }
        for (index, entry) in self.paths.iter().enumerate() {
            entry.validate(&format!("xtask.clean.paths[{index}]"), true)?;
        }
        Ok(())
    }
}

impl CustomCleanPath {
    /// Return whether this custom path applies on `current_os`.
    #[must_use]
    pub fn applies_to_os(&self, current_os: &str) -> bool {
        self.platforms.is_empty()
            || self
                .platforms
                .iter()
                .any(|platform| platform_matches(platform, current_os))
    }

    /// Derive the display name and stable ID for this custom target from `resolved_path`.
    #[must_use]
    pub fn target_name(&self, resolved_path: &Path) -> String {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                resolved_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "custom".to_owned())
    }

    /// Validate this custom path entry.
    ///
    /// When `require_anchored` is `true`, the raw path must be absolute or start with `~`, `${VAR}`, or `%VAR%`.
    fn validate(&self, owner: &str, require_anchored: bool) -> Result<()> {
        let trimmed = self.path.trim();
        if trimmed.is_empty() {
            bail!("{owner}.path cannot be empty");
        }
        if let Some(name) = &self.name
            && name.trim().is_empty()
        {
            bail!("{owner}.name cannot be empty");
        }
        for platform in &self.platforms {
            if !SUPPORTED_PLATFORMS.contains(&platform.as_str()) {
                bail!(
                    "{owner} lists unknown platform '{platform}'. Supported: {}",
                    SUPPORTED_PLATFORMS.join(", ")
                );
            }
        }
        // A path written for another platform is never resolved here, and its form may not be absolute on this one.
        let applies_here = self.applies_to_os(crate::runner::current_os());
        if require_anchored && applies_here && !is_anchored_path_spec(trimmed) {
            bail!(
                "{owner}.path '{trimmed}' must be an absolute path or start with '~', '${{ENV}}', or '%ENV%' \
                 in global user configuration"
            );
        }
        Ok(())
    }
}

impl CleanTarget {
    /// Return whether this target matches a case-insensitive filter token (`id`, `alias`, or category slug).
    #[must_use]
    pub fn matches_filter(&self, filter: &str) -> bool {
        let needle = filter.trim();
        if needle.is_empty() {
            return false;
        }
        self.id.eq_ignore_ascii_case(needle)
            || self
                .alias
                .as_deref()
                .is_some_and(|alias| alias.eq_ignore_ascii_case(needle))
            || self.category.slug().eq_ignore_ascii_case(needle)
    }
}

impl CleanOptions {
    /// Merge CLI overrides, repository `[clean]` settings, and user `[xtask.clean]` settings into [`CleanOptions`].
    ///
    /// Precedence is `CLI > xtask.toml [clean] > ~/.config/cli-tools.toml [xtask.clean] > defaults`.
    ///
    /// # Errors
    ///
    /// Returns an error if both `--project` and `--global` are set, any size string is invalid,
    /// or any configured custom target resolves to an unsafe directory.
    pub fn resolve(
        cli: &CliCleanOverrides,
        repo: Option<&RepoCleanConfig>,
        user: &UserCleanConfig,
        project_root: Option<&Path>,
        current_os: &str,
        builtin_mode: bool,
    ) -> Result<Self> {
        if cli.project_only && cli.global_only {
            bail!("Choose either --project or --global, not both");
        }
        if cli.global_only && !cli.paths.is_empty() {
            bail!("Cannot combine --global with explicit project paths");
        }
        user.validate()?;
        if let Some(repo) = repo {
            repo.validate()?;
        }

        let days = cli
            .days
            .or_else(|| repo.and_then(|config| config.days))
            .or(user.days)
            .unwrap_or(DEFAULT_DAYS);

        let min_size = match cli.min_size {
            Some(bytes) => bytes,
            None => parse_layered_size(
                repo.and_then(|config| config.min_size.as_deref()),
                user.min_size.as_deref(),
            )?
            .unwrap_or(0),
        };

        let warn_size = match cli.warn_size {
            Some(bytes) => Some(bytes),
            None => parse_layered_size(
                repo.and_then(|config| config.warn_size.as_deref()),
                user.warn_size.as_deref(),
            )?,
        };

        let warn_target_size = parse_layered_size(
            repo.and_then(|config| config.warn_target_size.as_deref()),
            user.warn_target_size.as_deref(),
        )?;

        let scope = resolve_scope(cli, repo, user, builtin_mode);
        let max_depth = user.max_depth.unwrap_or(DEFAULT_MAX_DEPTH);
        let keep_executables = repo
            .and_then(|config| config.keep_executables)
            .or(user.keep_executables)
            .unwrap_or_default();
        let keep_empty_dir = repo
            .and_then(|config| config.keep_empty_dir)
            .or(user.keep_empty_dir)
            .unwrap_or(false);

        let disable_defaults = merge_lowercase_sets(
            &user.disable_defaults,
            repo.map_or(&[], |config| config.disable_defaults.as_slice()),
        );
        let target_filters = merge_lowercase_sets(&cli.targets, &[]);
        let skip = resolve_skip_paths(cli, repo, user, project_root);
        let scan_roots: Vec<PathBuf> = if builtin_mode {
            Vec::new()
        } else {
            user.scan_roots
                .iter()
                .filter_map(|raw| expand_path(raw))
                .filter(|path| path.is_absolute())
                .collect()
        };
        let custom_repo_targets =
            resolve_custom_repo_targets(repo, project_root, current_os, cli.days, days, keep_empty_dir)?;
        let custom_user_targets =
            resolve_custom_user_targets(user, project_root, current_os, cli.days, days, keep_empty_dir)?;

        Ok(Self {
            dry_run: cli.dry_run,
            force: cli.force,
            days,
            min_size,
            warn_size,
            warn_target_size,
            scope,
            project_root: project_root.map(Path::to_path_buf),
            scan_roots,
            explicit_paths: cli.paths.clone(),
            max_depth,
            skip,
            disable_defaults,
            target_filters,
            keep_executables,
            keep_empty_dir,
            custom_repo_targets,
            custom_user_targets,
            quiet: cli.quiet,
            verbose: cli.verbose,
        })
    }

    /// Return whether project targets should be scanned.
    #[must_use]
    pub const fn includes_project(&self) -> bool {
        matches!(self.scope, CleanScope::All | CleanScope::Project)
    }

    /// Return whether global targets should be scanned.
    #[must_use]
    pub const fn includes_global(&self) -> bool {
        matches!(self.scope, CleanScope::All | CleanScope::Global)
    }
}

impl CleanTargetCategory {
    /// Short lowercase category slug used for `-t/--target` filtering and `disable_defaults`.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Cmake => "cmake",
            Self::Xcode => "xcode",
            Self::Go => "go",
            Self::Ccache => "ccache",
            Self::CargoRegistry => "cargo-registry",
            Self::PackageManager => "package-manager",
            Self::Custom => "custom",
        }
    }

    /// Human-readable display label for report tables.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Cmake => "CMake",
            Self::Xcode => "Xcode",
            Self::Go => "Go",
            Self::Ccache => "ccache",
            Self::CargoRegistry => "Cargo",
            Self::PackageManager => "Package",
            Self::Custom => "Custom",
        }
    }
}

/// Expand leading `~` and `${VAR}` or `%VAR%` environment placeholders using the process environment.
///
/// Returns `None` if a referenced environment variable or home directory cannot be resolved,
/// preventing an unset variable from silently collapsing into a root path such as `/cache`.
#[must_use]
pub fn expand_path(raw: &str) -> Option<PathBuf> {
    expand_path_with(raw, dirs::home_dir().as_deref(), &|key| std::env::var(key).ok())
}

/// Expand leading `~` and `${VAR}` or `%VAR%` placeholders using caller-provided lookups.
#[must_use]
pub fn expand_path_with(
    raw: &str,
    home_dir: Option<&Path>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let expanded_vars = expand_env_placeholders(trimmed, env_lookup)?;
    if expanded_vars == "~" {
        return home_dir.map(Path::to_path_buf);
    }
    if let Some(rest) = expanded_vars
        .strip_prefix("~/")
        .or_else(|| expanded_vars.strip_prefix("~\\"))
    {
        return home_dir.map(|home| home.join(rest));
    }
    Some(PathBuf::from(expanded_vars))
}

/// Verify that `path` is not a dangerous root, system directory, `project_root` ancestor, or user home ancestor.
///
/// # Errors
///
/// Returns an error naming the unsafe directory if deleting `path` would risk broad data loss.
pub fn validate_safe_target_path(path: &Path, project_root: Option<&Path>) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("Refusing to clean an empty path");
    }

    let normalized = normalize_for_safety(path);
    if is_root_path(&normalized) {
        bail!("Refusing to clean filesystem root '{}'", path.display());
    }

    if let Some(root) = project_root
        && normalize_for_safety(root).starts_with(&normalized)
    {
        bail!(
            "Refusing to clean project root or ancestor directory '{}'",
            path.display()
        );
    }

    if let Some(home) = dirs::home_dir() {
        let home_norm = normalize_for_safety(&home);
        if home_norm.starts_with(&normalized) {
            bail!("Refusing to clean user home or ancestor directory '{}'", path.display());
        }
        let protected_home_dirs = [
            home_norm.join("Library"),
            home_norm.join("Library").join("Caches"),
            home_norm.join("Library").join("Developer"),
            home_norm.join("Library").join("Application Support"),
            home_norm.join("Desktop"),
            home_norm.join("Documents"),
            home_norm.join("Downloads"),
            home_norm.join("AppData"),
            home_norm.join("AppData").join("Local"),
            home_norm.join("AppData").join("Roaming"),
        ];
        if protected_home_dirs.iter().any(|protected| protected == &normalized) {
            bail!("Refusing to clean protected user directory '{}'", path.display());
        }
    }

    if let Some(cache_dir) = dirs::cache_dir()
        && normalize_for_safety(&cache_dir) == normalized
    {
        bail!("Refusing to clean top-level cache root '{}'", path.display());
    }
    if let Some(data_local) = dirs::data_local_dir()
        && normalize_for_safety(&data_local) == normalized
    {
        bail!("Refusing to clean top-level local data directory '{}'", path.display());
    }
    if normalize_for_safety(&std::env::temp_dir()) == normalized {
        bail!("Refusing to clean system temporary directory '{}'", path.display());
    }

    let protected_system_paths = [
        "/tmp",
        "/private/tmp",
        "/var",
        "/private/var",
        "/usr",
        "/etc",
        "/opt",
        "/System",
        "/Users",
        "/home",
        "/root",
    ];
    for protected in protected_system_paths {
        if normalized == Path::new(protected) {
            bail!("Refusing to clean protected system directory '{}'", path.display());
        }
    }

    #[cfg(windows)]
    {
        let directories = windows_system_directories(&|name| std::env::var(name).ok());
        let target = folded_components(&normalized);
        let system_root = folded_components(&normalize_for_safety(&directories.system_root));
        let is_protected = target.starts_with(&system_root)
            || directories
                .protected
                .iter()
                .any(|protected| folded_components(&normalize_for_safety(protected)) == target);
        if is_protected {
            bail!("Refusing to clean protected system directory '{}'", path.display());
        }
    }

    Ok(())
}

/// Normalize a path lexically (or canonically if it exists) for consistent safety comparisons.
///
/// The result never carries the Windows verbatim prefix, which canonicalizing keeps for a long path,
/// so a long path still starts with the normalized form of each of its ancestors.
pub(crate) fn normalize_for_safety(path: &Path) -> PathBuf {
    if path.exists()
        && let Ok(canonical) = dunce::canonicalize(path)
    {
        return without_verbatim_prefix(&canonical);
    }
    let lexical = lexical_normalize(path);
    if lexical.exists()
        && let Ok(canonical) = dunce::canonicalize(&lexical)
    {
        return without_verbatim_prefix(&canonical);
    }
    without_verbatim_prefix(&lexical)
}

/// Collapse `.` and `..` components without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// List the Windows system directories, read from the environment through `env_lookup`.
///
/// A variable that is missing or blank falls back to its standard location on the system drive.
#[cfg(any(windows, test))]
fn windows_system_directories(env_lookup: &dyn Fn(&str) -> Option<String>) -> WindowsSystemDirectories {
    let lookup = |name: &str| {
        env_lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let system_drive = lookup("SystemDrive").unwrap_or_else(|| "C:".to_owned());
    let on_system_drive = |name: &str| PathBuf::from(format!(r"{system_drive}\{name}"));
    let from_variable = |variable: &str, default_name: &str| {
        lookup(variable).map_or_else(|| on_system_drive(default_name), PathBuf::from)
    };
    WindowsSystemDirectories {
        system_root: from_variable("SystemRoot", "Windows"),
        protected: vec![
            from_variable("ProgramFiles", "Program Files"),
            from_variable("ProgramFiles(x86)", "Program Files (x86)"),
            from_variable("ProgramData", "ProgramData"),
            from_variable("PUBLIC", r"Users\Public"),
            on_system_drive("Users"),
        ],
    }
}

/// Split `path` into lowercase components, the form Windows compares paths in.
#[cfg(any(windows, test))]
fn folded_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

/// Whether a path that is not absolute still names a drive or starts at a root,
/// as "C:cache" and "/cache" do on Windows.
///
/// Joining such a path to a directory replaces the drive or the whole directory instead of extending it.
fn names_a_drive_or_root(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
}

/// Whether `path` has no normal path components beyond a root or drive prefix.
fn is_root_path(path: &Path) -> bool {
    !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
}

/// Whether `raw` is absolute or starts with `~`, `${VAR}`, or `%VAR%`.
fn is_anchored_path_spec(raw: &str) -> bool {
    Path::new(raw).is_absolute()
        || raw == "~"
        || raw.starts_with("~/")
        || raw.starts_with("~\\")
        || raw.starts_with("${")
        || (raw.starts_with('%') && raw.get(1..).is_some_and(|rest| rest.contains('%')))
}

/// Replace `${VAR}` and `%VAR%` placeholders using `env_lookup`, returning `None` if any variable is missing.
fn expand_env_placeholders(raw: &str, env_lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut output = String::with_capacity(raw.len());
    let mut rest = raw;

    while !rest.is_empty() {
        let next_dollar = rest.find("${");
        let next_percent = rest.find('%');
        let handle_dollar = match (next_dollar, next_percent) {
            (Some(dollar), Some(percent)) => Some(dollar < percent),
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        };
        match handle_dollar {
            Some(true) => {
                let dollar = next_dollar?;
                output.push_str(rest.get(..dollar)?);
                let after = rest.get(dollar + 2..)?;
                let end = after.find('}')?;
                let name = after.get(..end)?;
                if name.is_empty() {
                    return None;
                }
                let value = env_lookup(name).filter(|value| !value.is_empty())?;
                output.push_str(&value);
                rest = after.get(end + 1..)?;
            }
            Some(false) => {
                let percent = next_percent?;
                output.push_str(rest.get(..percent)?);
                let after = rest.get(percent + 1..)?;
                let Some(end) = after.find('%') else {
                    output.push('%');
                    output.push_str(after);
                    break;
                };
                let name = after.get(..end)?;
                if name.is_empty()
                    || !name
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || character == '_')
                {
                    output.push('%');
                    rest = after;
                    continue;
                }
                let value = env_lookup(name).filter(|value| !value.is_empty())?;
                output.push_str(&value);
                rest = after.get(end + 1..)?;
            }
            None => {
                output.push_str(rest);
                break;
            }
        }
    }

    Some(output)
}

/// Determine the active clean scope from CLI, repository, user, and builtin defaults.
fn resolve_scope(
    cli: &CliCleanOverrides,
    repo: Option<&RepoCleanConfig>,
    user: &UserCleanConfig,
    builtin_mode: bool,
) -> CleanScope {
    if cli.project_only {
        CleanScope::Project
    } else if cli.global_only {
        CleanScope::Global
    } else if !cli.paths.is_empty() {
        CleanScope::Project
    } else if builtin_mode {
        if repo.and_then(|config| config.include_global).unwrap_or(false) {
            CleanScope::All
        } else {
            CleanScope::Project
        }
    } else if let Some(include_global) = repo.and_then(|config| config.include_global) {
        if include_global {
            CleanScope::All
        } else {
            CleanScope::Project
        }
    } else {
        user.scope.unwrap_or(CleanScope::All)
    }
}

/// Collect normalized lowercase non-empty tokens from two slices into a set.
fn merge_lowercase_sets(first: &[String], second: &[String]) -> BTreeSet<String> {
    first
        .iter()
        .chain(second)
        .map(|entry| entry.trim().to_ascii_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// Resolve skip paths from user config, repository config, and CLI overrides.
fn resolve_skip_paths(
    cli: &CliCleanOverrides,
    repo: Option<&RepoCleanConfig>,
    user: &UserCleanConfig,
    project_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut skip = Vec::new();
    for raw in &user.skip {
        if let Some(expanded) = expand_path(raw) {
            skip.push(expanded);
        }
    }
    if let (Some(repo), Some(root)) = (repo, project_root) {
        for raw in &repo.skip {
            if let Some(expanded) = expand_path(raw) {
                skip.push(if expanded.is_absolute() {
                    expanded
                } else {
                    root.join(expanded)
                });
            }
        }
    }
    skip.extend(cli.skip.iter().cloned());
    skip
}

/// Resolve and safety-validate custom repository paths from `[clean].paths`.
fn resolve_custom_repo_targets(
    repo: Option<&RepoCleanConfig>,
    project_root: Option<&Path>,
    current_os: &str,
    cli_days: Option<u64>,
    default_days: u64,
    default_keep_empty_dir: bool,
) -> Result<Vec<CleanTarget>> {
    let mut targets = Vec::new();
    if let (Some(repo), Some(root)) = (repo, project_root) {
        for entry in &repo.paths {
            if !entry.applies_to_os(current_os) {
                continue;
            }
            let Some(expanded) = expand_path(&entry.path) else {
                continue;
            };
            let resolved = if expanded.is_absolute() {
                expanded
            } else if names_a_drive_or_root(&expanded) {
                bail!(
                    "[clean].paths entry '{}' must be an absolute path or a path relative to the project root",
                    entry.path.trim()
                );
            } else {
                root.join(expanded)
            };
            validate_safe_target_path(&resolved, Some(root))?;
            let name = entry.target_name(&resolved);
            targets.push(CleanTarget {
                id: slugify_id(&name),
                alias: None,
                label: name,
                category: CleanTargetCategory::Custom,
                scope: CleanTargetScope::Project,
                path: resolved,
                project_root: Some(root.to_path_buf()),
                granularity: entry.granularity.unwrap_or(CleanGranularity::Whole),
                days: cli_days.or(entry.days).unwrap_or(default_days),
                keep_empty_dir: entry.keep_empty_dir.unwrap_or(default_keep_empty_dir),
            });
        }
    }
    Ok(targets)
}

/// Resolve and safety-validate custom global paths from `[xtask.clean].paths`.
fn resolve_custom_user_targets(
    user: &UserCleanConfig,
    project_root: Option<&Path>,
    current_os: &str,
    cli_days: Option<u64>,
    default_days: u64,
    default_keep_empty_dir: bool,
) -> Result<Vec<CleanTarget>> {
    let mut targets = Vec::new();
    for entry in &user.paths {
        if !entry.applies_to_os(current_os) {
            continue;
        }
        let Some(expanded) = expand_path(&entry.path) else {
            continue;
        };
        if !expanded.is_absolute() {
            continue;
        }
        validate_safe_target_path(&expanded, project_root)?;
        let name = entry.target_name(&expanded);
        targets.push(CleanTarget {
            id: slugify_id(&name),
            alias: None,
            label: name,
            category: CleanTargetCategory::Custom,
            scope: CleanTargetScope::Global,
            path: expanded,
            project_root: None,
            granularity: entry.granularity.unwrap_or(CleanGranularity::Whole),
            days: cli_days.or(entry.days).unwrap_or(default_days),
            keep_empty_dir: entry.keep_empty_dir.unwrap_or(default_keep_empty_dir),
        });
    }
    Ok(targets)
}

/// Parse an optional size string with clear config key context.
fn validate_optional_size(raw: Option<&str>, key: &str) -> Result<()> {
    if let Some(raw) = raw {
        parse_size(raw).with_context(|| format!("Invalid {key} value '{raw}'"))?;
    }
    Ok(())
}

/// Parse the higher-precedence size string from repo or user config.
fn parse_layered_size(repo: Option<&str>, user: Option<&str>) -> Result<Option<u64>> {
    repo.or(user).map(parse_size).transpose()
}

/// Turn a display label into a lowercase dash-separated target identifier.
fn slugify_id(label: &str) -> String {
    let mut slug = String::with_capacity(label.len());
    let mut last_dash = true;
    for character in label.chars() {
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
        "custom".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Serde default for boolean settings that default to enabled.
const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod test_clean_config {
    use super::*;

    #[test]
    fn parses_repo_and_user_clean_configs_with_all_fields() {
        let repo: RepoCleanConfig = toml::from_str(
            r#"
            enabled = true
            days = 14
            min_size = "50MB"
            warn_size = "10GB"
            warn_target_size = "4GB"
            include_global = false
            disable_defaults = ["homebrew"]
            skip = ["vendor/sub"]
            keep_executables = "extract"
            keep_empty_dir = true

            [[paths]]
            name = "CMake scratch"
            path = "build/scratch"
            days = 3
            granularity = "children"
            platforms = ["unix"]
            "#,
        )
        .unwrap();
        repo.validate().unwrap();
        assert_eq!(repo.days, Some(14));
        assert_eq!(repo.keep_executables, Some(KeepExecutables::Extract));
        assert_eq!(repo.paths.len(), 1);
        assert_eq!(repo.paths[0].granularity, Some(CleanGranularity::Children));

        let user: UserCleanConfig = toml::from_str(
            r#"
            days = 7
            min_size = "100MB"
            warn_size = "25GB"
            warn_target_size = "5GB"
            scope = "all"
            scan_roots = ["~/Developer"]
            max_depth = 5
            skip = ["~/Downloads"]
            disable_defaults = ["ccache"]
            keep_executables = "same_dir"
            keep_empty_dir = false

            [[paths]]
            name = "npm cache"
            path = "~/.npm"
            granularity = "files"
            "#,
        )
        .unwrap();
        user.validate().unwrap();
        assert_eq!(user.scope, Some(CleanScope::All));
        assert_eq!(user.max_depth, Some(5));
        assert_eq!(user.keep_executables, Some(KeepExecutables::SameDir));
    }

    #[test]
    fn rejects_unknown_keys_bad_sizes_zero_depth_and_relative_user_paths() {
        assert!(toml::from_str::<RepoCleanConfig>("unknown = 1\n").is_err());
        assert!(toml::from_str::<UserCleanConfig>("unknown = 1\n").is_err());

        let bad_size: RepoCleanConfig = toml::from_str("warn_size = '10XB'\n").unwrap();
        assert!(bad_size.validate().is_err());

        let zero_depth: UserCleanConfig = toml::from_str("max_depth = 0\n").unwrap();
        assert!(zero_depth.validate().is_err());

        let relative_user: UserCleanConfig = toml::from_str("[[paths]]\npath = 'relative/cache'\n").unwrap();
        assert!(relative_user.validate().is_err());

        let bad_platform: RepoCleanConfig =
            toml::from_str("[[paths]]\npath = 'build'\nplatforms = ['beos']\n").unwrap();
        assert!(bad_platform.validate().is_err());
    }

    #[test]
    fn accepts_a_user_path_of_another_platform_that_is_not_anchored_here() {
        let (foreign_path, foreign_platforms, current_platforms) = if cfg!(windows) {
            ("/Users/tester/Library/Caches/tool", ["macos", "unix"], ["windows"])
        } else {
            (r"C:\Users\tester\AppData\Local\tool", ["windows", "windows"], ["unix"])
        };
        assert!(!Path::new(foreign_path).is_absolute());

        for platform in foreign_platforms {
            let foreign: UserCleanConfig = toml::from_str(&format!(
                "[[paths]]\npath = '{foreign_path}'\nplatforms = ['{platform}']\n"
            ))
            .unwrap();
            foreign.validate().unwrap();
            let resolved = CleanOptions::resolve(
                &CliCleanOverrides::default(),
                None,
                &foreign,
                None,
                crate::runner::current_os(),
                false,
            )
            .unwrap();
            assert_eq!(resolved.custom_user_targets, [] as [CleanTarget; 0]);
        }

        for platforms in [String::new(), format!("platforms = ['{}']\n", current_platforms[0])] {
            let applies_here: UserCleanConfig =
                toml::from_str(&format!("[[paths]]\npath = '{foreign_path}'\n{platforms}")).unwrap();
            assert!(applies_here.validate().is_err(), "{platforms}");
        }

        let bad_foreign: UserCleanConfig = toml::from_str(&format!(
            "[[paths]]\npath = ' '\nplatforms = ['{}']\n",
            foreign_platforms[0]
        ))
        .unwrap();
        assert!(bad_foreign.validate().is_err());
    }

    #[test]
    fn layers_cli_over_repo_over_user_over_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        let user: UserCleanConfig = toml::from_str(
            r#"
            days = 30
            min_size = "200MB"
            warn_size = "20GB"
            warn_target_size = "5GB"
            disable_defaults = ["ccache"]
            "#,
        )
        .unwrap();
        let repo: RepoCleanConfig = toml::from_str(
            r#"
            days = 14
            warn_size = "10GB"
            disable_defaults = ["homebrew"]
            [[paths]]
            name = "Local Cache"
            path = "build/cache"
            "#,
        )
        .unwrap();
        let cli = CliCleanOverrides {
            days: Some(3),
            warn_size: Some(1_000_000_000),
            ..CliCleanOverrides::default()
        };

        let resolved = CleanOptions::resolve(&cli, Some(&repo), &user, Some(&project_root), "macos", false).unwrap();
        assert_eq!(resolved.days, 3);
        assert_eq!(resolved.min_size, 200_000_000);
        assert_eq!(resolved.warn_size, Some(1_000_000_000));
        assert_eq!(resolved.warn_target_size, Some(5_000_000_000));
        assert!(resolved.disable_defaults.contains("ccache"));
        assert!(resolved.disable_defaults.contains("homebrew"));
        assert_eq!(resolved.custom_repo_targets.len(), 1);
        assert_eq!(resolved.custom_repo_targets[0].id, "local-cache");
        assert_eq!(resolved.custom_repo_targets[0].path, project_root.join("build/cache"));
    }

    #[test]
    fn rejects_both_project_and_global_flags() {
        let cli = CliCleanOverrides {
            project_only: true,
            global_only: true,
            ..CliCleanOverrides::default()
        };
        assert!(CleanOptions::resolve(&cli, None, &UserCleanConfig::default(), None, "macos", false).is_err());
    }

    #[test]
    fn rejects_global_flag_with_explicit_paths() {
        let cli = CliCleanOverrides {
            global_only: true,
            paths: vec![PathBuf::from("subdir")],
            ..CliCleanOverrides::default()
        };
        assert!(CleanOptions::resolve(&cli, None, &UserCleanConfig::default(), None, "macos", false).is_err());
    }

    #[test]
    fn cli_days_overrides_per_target_days_on_custom_targets() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        let user_cache = temp.path().join("user-cache");
        let user_default = temp.path().join("user-default");
        std::fs::create_dir_all(&project_root).unwrap();

        let user: UserCleanConfig = toml::from_str(&format!(
            r#"
            days = 30
            [[paths]]
            name = "User Custom"
            path = '{}'
            days = 5
            [[paths]]
            name = "User Inherited"
            path = '{}'
            "#,
            user_cache.display(),
            user_default.display()
        ))
        .unwrap();
        let repo: RepoCleanConfig = toml::from_str(
            r#"
            days = 14
            [[paths]]
            name = "Repo Custom"
            path = "build/custom"
            days = 3
            [[paths]]
            name = "Repo Inherited"
            path = "build/inherited"
            "#,
        )
        .unwrap();

        let without_cli_days = CleanOptions::resolve(
            &CliCleanOverrides::default(),
            Some(&repo),
            &user,
            Some(&project_root),
            "macos",
            false,
        )
        .unwrap();
        assert_eq!(without_cli_days.custom_repo_targets[0].days, 3);
        assert_eq!(without_cli_days.custom_repo_targets[1].days, 14);
        assert_eq!(without_cli_days.custom_user_targets[0].days, 5);
        assert_eq!(without_cli_days.custom_user_targets[1].days, 14);

        let with_cli_days = CleanOptions::resolve(
            &CliCleanOverrides {
                days: Some(21),
                ..CliCleanOverrides::default()
            },
            Some(&repo),
            &user,
            Some(&project_root),
            "macos",
            false,
        )
        .unwrap();
        assert_eq!(with_cli_days.custom_repo_targets[0].days, 21);
        assert_eq!(with_cli_days.custom_repo_targets[1].days, 21);
        assert_eq!(with_cli_days.custom_user_targets[0].days, 21);
        assert_eq!(with_cli_days.custom_user_targets[1].days, 21);
    }
}

#[cfg(test)]
mod test_path_expansion_and_safety {
    use super::*;

    #[test]
    fn expands_tilde_and_environment_variables_and_returns_none_when_missing() {
        let home = Path::new("/Users/tester");
        let env = |name: &str| match name {
            "CACHE_ROOT" => Some("/var/caches".to_owned()),
            "LOCALAPPDATA" => Some("C:\\Users\\tester\\AppData\\Local".to_owned()),
            _ => None,
        };

        assert_eq!(
            expand_path_with("~/Library/Caches/Foo", Some(home), &env),
            Some(PathBuf::from("/Users/tester/Library/Caches/Foo"))
        );
        assert_eq!(
            expand_path_with("${CACHE_ROOT}/go-build", Some(home), &env),
            Some(PathBuf::from("/var/caches/go-build"))
        );
        assert_eq!(
            expand_path_with("%LOCALAPPDATA%\\Temp\\WinGet", Some(home), &env),
            Some(PathBuf::from("C:\\Users\\tester\\AppData\\Local\\Temp\\WinGet"))
        );
        assert_eq!(expand_path_with("${UNSET_VAR}/cache", Some(home), &env), None);
        assert_eq!(expand_path_with("%UNSET_VAR%\\cache", Some(home), &env), None);
        assert_eq!(expand_path_with("   ", Some(home), &env), None);
    }

    #[test]
    fn refuses_dangerous_roots_and_project_root() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("repo");
        std::fs::create_dir_all(project.join("target")).unwrap();

        assert!(validate_safe_target_path(Path::new("/"), None).is_err());
        assert!(validate_safe_target_path(&project, Some(&project)).is_err());
        assert!(validate_safe_target_path(&std::env::temp_dir(), None).is_err());
        if let Some(home) = dirs::home_dir() {
            assert!(validate_safe_target_path(&home, None).is_err());
            assert!(validate_safe_target_path(&home.join("Library"), None).is_err());
            assert!(validate_safe_target_path(&home.join("Library/Caches"), None).is_err());
        }
        assert!(validate_safe_target_path(&project.join("target"), Some(&project)).is_ok());
    }

    #[test]
    fn lists_the_windows_system_directories_from_the_environment() {
        let env = |name: &str| match name {
            "SystemRoot" => Some(r"D:\WinNT".to_owned()),
            "SystemDrive" => Some("D:".to_owned()),
            "ProgramFiles" => Some(r"D:\Program Files".to_owned()),
            "ProgramFiles(x86)" => Some(r"D:\Program Files (x86)".to_owned()),
            "ProgramData" => Some(r"D:\ProgramData".to_owned()),
            "PUBLIC" => Some(r"D:\Users\Public".to_owned()),
            _ => None,
        };
        let directories = windows_system_directories(&env);
        assert_eq!(directories.system_root, PathBuf::from(r"D:\WinNT"));
        assert_eq!(
            directories.protected,
            [
                r"D:\Program Files",
                r"D:\Program Files (x86)",
                r"D:\ProgramData",
                r"D:\Users\Public",
                r"D:\Users",
            ]
            .map(PathBuf::from)
        );

        let defaults = windows_system_directories(&|_| None);
        assert_eq!(defaults.system_root, PathBuf::from(r"C:\Windows"));
        assert_eq!(
            defaults.protected,
            [
                r"C:\Program Files",
                r"C:\Program Files (x86)",
                r"C:\ProgramData",
                r"C:\Users\Public",
                r"C:\Users",
            ]
            .map(PathBuf::from)
        );

        let blank = windows_system_directories(&|_| Some("  ".to_owned()));
        assert_eq!(blank.system_root, PathBuf::from(r"C:\Windows"));
    }

    #[test]
    #[cfg(windows)]
    fn refuses_windows_system_directories() {
        let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let system_drive = std::env::var("SystemDrive").unwrap();
        let refused = [
            system_root.clone(),
            system_root.join("System32"),
            system_root.join("System32").join("drivers"),
            system_root.join("Temp"),
            PathBuf::from(system_root.to_string_lossy().to_lowercase()),
            PathBuf::from(system_root.to_string_lossy().to_uppercase())
                .join("no-such-cli-tools-directory")
                .join("cache"),
            PathBuf::from(std::env::var_os("ProgramFiles").unwrap()),
            PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap()),
            PathBuf::from(std::env::var_os("ProgramData").unwrap()),
            PathBuf::from(std::env::var_os("PUBLIC").unwrap()),
        ];
        for path in refused {
            let error = validate_safe_target_path(&path, None).unwrap_err();
            assert!(
                error.to_string().contains("protected system directory"),
                "{}: {error}",
                path.display()
            );
        }

        // The directory of all user profiles is refused as an ancestor of the home directory or as a system directory.
        assert!(validate_safe_target_path(&PathBuf::from(format!(r"{system_drive}\Users")), None).is_err());

        let program_data = PathBuf::from(std::env::var_os("ProgramData").unwrap());
        validate_safe_target_path(&program_data.join("cli-tools-test-cache"), None).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn refuses_an_ancestor_of_a_project_root_with_a_long_path() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let mut project = workspace.clone();
        for _ in 0..8 {
            project.push("a".repeat(40));
        }
        std::fs::create_dir_all(project.join("target")).unwrap();
        assert!(project.as_os_str().len() > 260);

        assert!(validate_safe_target_path(&workspace, Some(&project)).is_err());
        assert!(validate_safe_target_path(project.parent().unwrap(), Some(&project)).is_err());
        assert!(validate_safe_target_path(&project, Some(&project)).is_err());
        assert!(validate_safe_target_path(&project.join("target"), Some(&project)).is_ok());
    }

    #[test]
    #[cfg(windows)]
    fn refuses_a_repository_path_without_a_drive_or_without_a_root() {
        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();

        for raw in ["/opt/cache", r"\opt\cache", "C:cache", "Q:cache"] {
            let repo: RepoCleanConfig = toml::from_str(&format!("[[paths]]\npath = '{raw}'\n")).unwrap();
            let error = CleanOptions::resolve(
                &CliCleanOverrides::default(),
                Some(&repo),
                &UserCleanConfig::default(),
                Some(&project_root),
                "windows",
                false,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("relative to the project root"),
                "{raw}: {error}"
            );
        }

        let foreign: RepoCleanConfig =
            toml::from_str("[[paths]]\npath = '/opt/cache'\nplatforms = ['unix']\n").unwrap();
        let resolved = CleanOptions::resolve(
            &CliCleanOverrides::default(),
            Some(&foreign),
            &UserCleanConfig::default(),
            Some(&project_root),
            "windows",
            false,
        )
        .unwrap();
        assert_eq!(resolved.custom_repo_targets, [] as [CleanTarget; 0]);

        let relative: RepoCleanConfig = toml::from_str("[[paths]]\npath = 'build/cache'\n").unwrap();
        let resolved = CleanOptions::resolve(
            &CliCleanOverrides::default(),
            Some(&relative),
            &UserCleanConfig::default(),
            Some(&project_root),
            "windows",
            false,
        )
        .unwrap();
        assert_eq!(resolved.custom_repo_targets[0].path, project_root.join("build/cache"));
    }

    #[test]
    fn refuses_ancestors_of_project_root_and_home_directory() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let project = workspace.join("nested/repo");
        std::fs::create_dir_all(project.join("target")).unwrap();

        assert!(validate_safe_target_path(&project.join(".."), Some(&project)).is_err());
        assert!(validate_safe_target_path(&project.join("../.."), Some(&project)).is_err());
        assert!(validate_safe_target_path(&workspace, Some(&project)).is_err());
        assert!(validate_safe_target_path(&project.join("sub/../.."), Some(&project)).is_err());
        assert!(validate_safe_target_path(&workspace.join("sibling-cache"), Some(&project)).is_ok());

        if let Some(home) = dirs::home_dir() {
            for ancestor in home.ancestors() {
                assert!(
                    validate_safe_target_path(ancestor, None).is_err(),
                    "expected ancestor '{}' of home directory to be rejected",
                    ancestor.display()
                );
            }
        }
    }
}

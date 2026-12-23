//! Platform-specific default global cache targets for `xtask clean`.
//!
//! Resolves well-known toolchain and package manager caches on macOS, Linux, and Windows,
//! respecting standard environment variable overrides
//! (`GOCACHE`, `CCACHE_DIR`, `CARGO_HOME`, `HOMEBREW_CACHE`, `SCOOP`, `XDG_CACHE_HOME`, `LOCALAPPDATA`, and `TEMP`).
//! Absent directories are skipped later during scanning,
//! and individual defaults can be disabled through `disable_defaults`.
//! The unpacked Cargo registry sources are the exception that reads the disk here,
//! since they get one target per registry index directory found under `registry/src`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::config::{CleanGranularity, CleanTarget, CleanTargetCategory, CleanTargetScope};
use crate::platform::Platform;

/// Snapshot of user directories and environment variables used to resolve platform defaults.
#[derive(Clone, Debug, Default)]
pub struct PlatformEnv {
    /// User home directory, for example `/Users/alice` or `C:\Users\alice`.
    pub home_dir: Option<PathBuf>,
    /// Platform user cache directory (`~/Library/Caches`, `~/.cache`, or `%LOCALAPPDATA%`).
    pub cache_dir: Option<PathBuf>,
    /// Platform local application data directory (`%LOCALAPPDATA%` on Windows).
    pub local_data_dir: Option<PathBuf>,
    /// Environment variables consulted for cache overrides.
    pub vars: BTreeMap<String, String>,
}

impl PlatformEnv {
    /// Capture user directories and relevant cache environment variables from the current process.
    #[must_use]
    pub fn from_process() -> Self {
        let keys = [
            "GOCACHE",
            "CCACHE_DIR",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "HOMEBREW_CACHE",
            "SCOOP",
            "XDG_CACHE_HOME",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
        ];
        let vars = keys
            .into_iter()
            .filter_map(|key| {
                std::env::var(key)
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .map(|value| (key.to_owned(), value))
            })
            .collect();
        Self {
            home_dir: dirs::home_dir(),
            cache_dir: dirs::cache_dir(),
            local_data_dir: dirs::data_local_dir(),
            vars,
        }
    }

    /// Return the non-empty environment variable value for `key`, if set.
    #[must_use]
    pub fn var(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(String::as_str).filter(|value| !value.is_empty())
    }

    /// Return the user cache root of `platform`, which follows the XDG directories on an unsupported platform.
    fn cache_root(&self, platform: Platform) -> Option<PathBuf> {
        match platform {
            Platform::MacOs => self
                .home_dir
                .as_deref()
                .map(|home| home.join("Library").join("Caches"))
                .or_else(|| self.cache_dir.clone()),
            Platform::Windows => self
                .var("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| self.local_data_dir.clone())
                .or_else(|| self.cache_dir.clone()),
            Platform::Linux | Platform::Unsupported => self
                .var("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .or_else(|| self.cache_dir.clone())
                .or_else(|| self.home_dir.as_deref().map(|home| home.join(".cache"))),
        }
    }
}

/// Resolve the default global cache targets for the current operating system.
#[must_use]
pub fn default_global_targets(disable_defaults: &BTreeSet<String>, default_days: u64) -> Vec<CleanTarget> {
    default_global_targets_for(
        Platform::current(),
        &PlatformEnv::from_process(),
        disable_defaults,
        default_days,
    )
}

/// Resolve the default global cache targets for `platform` using `env`,
/// filtering out entries listed in `disable_defaults`.
#[must_use]
pub fn default_global_targets_for(
    platform: Platform,
    env: &PlatformEnv,
    disable_defaults: &BTreeSet<String>,
    default_days: u64,
) -> Vec<CleanTarget> {
    let mut targets = Vec::new();
    let cache_root = env.cache_root(platform);

    // Go build cache (cross-platform).
    let go_cache = match env.var("GOCACHE") {
        Some(value) if value.eq_ignore_ascii_case("off") => None,
        Some(value) => Some(PathBuf::from(value)),
        None => cache_root.as_deref().map(|root| root.join("go-build")),
    };
    if let Some(path) = go_cache {
        push_if_enabled(
            &mut targets,
            disable_defaults,
            global_target(
                "go-build",
                None,
                "Go build cache",
                CleanTargetCategory::Go,
                path,
                CleanGranularity::Files,
                default_days,
            ),
        );
    }

    // ccache (cross-platform).
    let ccache_dir = env
        .var("CCACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| cache_root.as_deref().map(|root| root.join("ccache")));
    if let Some(path) = ccache_dir {
        push_if_enabled(
            &mut targets,
            disable_defaults,
            global_target(
                "ccache",
                None,
                "ccache",
                CleanTargetCategory::Ccache,
                path,
                CleanGranularity::Files,
                default_days,
            ),
        );
    }

    // Cargo registry cache and unpacked sources (cross-platform).
    let cargo_home = env
        .var("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env.home_dir.as_deref().map(|home| home.join(".cargo")));
    if let Some(cargo_home) = cargo_home {
        let registry = cargo_home.join("registry");
        push_if_enabled(
            &mut targets,
            disable_defaults,
            global_target(
                "cargo-registry-cache",
                Some("cargo-registry"),
                "Cargo registry cache",
                CleanTargetCategory::CargoRegistry,
                registry.join("cache"),
                CleanGranularity::Files,
                default_days,
            ),
        );
        // Unpacked sources keep the timestamps of their archive, so single files say nothing about use.
        // Each crate directory is judged as a whole, by the `.cargo-ok` marker written when it was unpacked.
        for index_directory in registry_source_indexes(&registry.join("src")) {
            push_if_enabled(
                &mut targets,
                disable_defaults,
                global_target(
                    "cargo-registry-src",
                    Some("cargo-registry"),
                    "Cargo registry sources",
                    CleanTargetCategory::CargoRegistry,
                    index_directory,
                    CleanGranularity::Children,
                    default_days,
                ),
            );
        }
    }

    match platform {
        Platform::MacOs => add_macos_defaults(&mut targets, env, cache_root.as_deref(), disable_defaults, default_days),
        Platform::Windows => add_windows_defaults(&mut targets, env, disable_defaults, default_days),
        Platform::Linux => add_linux_defaults(&mut targets, env, cache_root.as_deref(), disable_defaults, default_days),
        Platform::Unsupported => {}
    }

    targets
}

/// Add macOS-specific default targets: Xcode `DerivedData`, Xcode caches, and Homebrew download cache.
fn add_macos_defaults(
    targets: &mut Vec<CleanTarget>,
    env: &PlatformEnv,
    cache_root: Option<&Path>,
    disable_defaults: &BTreeSet<String>,
    default_days: u64,
) {
    if let Some(home) = env.home_dir.as_deref() {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "xcode-derived-data",
                Some("xcode"),
                "Xcode DerivedData",
                CleanTargetCategory::Xcode,
                home.join("Library").join("Developer").join("Xcode").join("DerivedData"),
                CleanGranularity::Children,
                default_days,
            ),
        );
    }
    if let Some(caches) = cache_root {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "xcode-caches",
                Some("xcode"),
                "Xcode caches",
                CleanTargetCategory::Xcode,
                caches.join("com.apple.dt.Xcode"),
                CleanGranularity::Children,
                default_days,
            ),
        );
    }
    let homebrew = env
        .var("HOMEBREW_CACHE")
        .map(PathBuf::from)
        .or_else(|| cache_root.map(|caches| caches.join("Homebrew")));
    if let Some(path) = homebrew {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "homebrew",
                None,
                "Homebrew cache",
                CleanTargetCategory::PackageManager,
                path,
                CleanGranularity::Children,
                default_days,
            ),
        );
    }
}

/// Add Windows-specific default targets: Scoop download cache and `WinGet` caches.
fn add_windows_defaults(
    targets: &mut Vec<CleanTarget>,
    env: &PlatformEnv,
    disable_defaults: &BTreeSet<String>,
    default_days: u64,
) {
    let scoop_cache = env
        .var("SCOOP")
        .map(|scoop| PathBuf::from(scoop).join("cache"))
        .or_else(|| env.home_dir.as_deref().map(|home| home.join("scoop").join("cache")));
    if let Some(path) = scoop_cache {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "scoop",
                None,
                "Scoop cache",
                CleanTargetCategory::PackageManager,
                path,
                CleanGranularity::Children,
                default_days,
            ),
        );
    }

    let local_app_data = env
        .var("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| env.local_data_dir.clone());
    let winget_local_temp = local_app_data.as_deref().map(|root| root.join("Temp").join("WinGet"));
    if let Some(path) = &winget_local_temp {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "winget-temp",
                Some("winget"),
                "WinGet temp downloads",
                CleanTargetCategory::PackageManager,
                path.clone(),
                CleanGranularity::Children,
                default_days,
            ),
        );
    }

    if let Some(temp_root) = env.var("TEMP").or_else(|| env.var("TMP")).map(PathBuf::from) {
        let winget_tmp = temp_root.join("WinGet");
        let duplicates_local_temp = winget_local_temp
            .as_deref()
            .is_some_and(|existing| existing == winget_tmp);
        if !duplicates_local_temp {
            push_if_enabled(
                targets,
                disable_defaults,
                global_target(
                    "winget-tmp",
                    Some("winget"),
                    "WinGet temp downloads",
                    CleanTargetCategory::PackageManager,
                    winget_tmp,
                    CleanGranularity::Children,
                    default_days,
                ),
            );
        }
    }

    if let Some(local_data) = local_app_data {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "winget-cache",
                Some("winget"),
                "WinGet local cache",
                CleanTargetCategory::PackageManager,
                local_data
                    .join("Packages")
                    .join("Microsoft.DesktopAppInstaller_8wekyb3d8bbwe")
                    .join("LocalCache"),
                CleanGranularity::Children,
                default_days,
            ),
        );
    }
}

/// Add Linux-specific default targets: Homebrew download cache.
fn add_linux_defaults(
    targets: &mut Vec<CleanTarget>,
    env: &PlatformEnv,
    cache_root: Option<&Path>,
    disable_defaults: &BTreeSet<String>,
    default_days: u64,
) {
    let homebrew = env
        .var("HOMEBREW_CACHE")
        .map(PathBuf::from)
        .or_else(|| cache_root.map(|caches| caches.join("Homebrew")));
    if let Some(path) = homebrew {
        push_if_enabled(
            targets,
            disable_defaults,
            global_target(
                "homebrew",
                None,
                "Homebrew cache",
                CleanTargetCategory::PackageManager,
                path,
                CleanGranularity::Children,
                default_days,
            ),
        );
    }
}

/// List the directories inside the unpacked Cargo sources directory, one per registry index, sorted by path.
///
/// Each holds one directory per unpacked crate version.
/// A sources directory that is missing or cannot be read gives no directories.
fn registry_source_indexes(sources: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(sources) else {
        return Vec::new();
    };
    let mut index_directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
        .map(|entry| entry.path())
        .collect();
    index_directories.sort();
    index_directories
}

/// Construct a global [`CleanTarget`] descriptor.
fn global_target(
    id: &str,
    alias: Option<&str>,
    label: &str,
    category: CleanTargetCategory,
    path: PathBuf,
    granularity: CleanGranularity,
    days: u64,
) -> CleanTarget {
    CleanTarget {
        id: id.to_owned(),
        alias: alias.map(ToOwned::to_owned),
        label: label.to_owned(),
        category,
        scope: CleanTargetScope::Global,
        path,
        project_root: None,
        granularity,
        days,
        keep_empty_dir: false,
    }
}

/// Append `target` unless its ID, alias, or category slug appears in `disable_defaults`.
fn push_if_enabled(targets: &mut Vec<CleanTarget>, disable_defaults: &BTreeSet<String>, target: CleanTarget) {
    let is_disabled = disable_defaults.iter().any(|disabled| target.matches_filter(disabled));
    if !is_disabled {
        targets.push(target);
    }
}

#[cfg(test)]
mod test_platform_defaults {
    use std::time::{Duration, SystemTime};

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::clean::config::{CleanOptions, CliCleanOverrides, UserCleanConfig};
    use crate::clean::scanner::scan_targets;

    fn macos_env() -> PlatformEnv {
        PlatformEnv {
            home_dir: Some(PathBuf::from("/Users/dev")),
            cache_dir: Some(PathBuf::from("/Users/dev/Library/Caches")),
            local_data_dir: None,
            vars: BTreeMap::new(),
        }
    }

    fn windows_env() -> PlatformEnv {
        PlatformEnv {
            home_dir: Some(PathBuf::from("C:\\Users\\dev")),
            cache_dir: Some(PathBuf::from("C:\\Users\\dev\\AppData\\Local")),
            local_data_dir: Some(PathBuf::from("C:\\Users\\dev\\AppData\\Local")),
            vars: BTreeMap::from([
                ("LOCALAPPDATA".to_owned(), "C:\\Users\\dev\\AppData\\Local".to_owned()),
                ("TEMP".to_owned(), "D:\\Temp".to_owned()),
            ]),
        }
    }

    fn linux_env() -> PlatformEnv {
        PlatformEnv {
            home_dir: Some(PathBuf::from("/home/dev")),
            cache_dir: Some(PathBuf::from("/home/dev/.cache")),
            local_data_dir: Some(PathBuf::from("/home/dev/.local/share")),
            vars: BTreeMap::new(),
        }
    }

    #[test]
    fn resolves_macos_defaults_and_honors_env_overrides() {
        let mut env = macos_env();
        env.vars
            .insert("HOMEBREW_CACHE".to_owned(), "/opt/brew-cache".to_owned());
        env.vars.insert("CARGO_HOME".to_owned(), "/opt/cargo".to_owned());

        let targets = default_global_targets_for(Platform::MacOs, &env, &BTreeSet::new(), 7);
        let by_id: BTreeMap<&str, &CleanTarget> = targets.iter().map(|target| (target.id.as_str(), target)).collect();

        assert_eq!(by_id["homebrew"].path, PathBuf::from("/opt/brew-cache"));
        assert_eq!(
            by_id["cargo-registry-cache"].path,
            PathBuf::from("/opt/cargo/registry/cache")
        );
        assert_eq!(
            by_id["xcode-derived-data"].path,
            PathBuf::from("/Users/dev/Library/Developer/Xcode/DerivedData")
        );
        assert_eq!(by_id["xcode-derived-data"].granularity, CleanGranularity::Children);
        assert_eq!(by_id["go-build"].granularity, CleanGranularity::Files);
        assert!(!by_id.contains_key("scoop"));
        assert!(!by_id.contains_key("winget-cache"));
    }

    #[test]
    fn resolves_windows_defaults_and_disables_by_alias_or_category() {
        let targets = default_global_targets_for(Platform::Windows, &windows_env(), &BTreeSet::new(), 14);
        let ids: Vec<&str> = targets.iter().map(|target| target.id.as_str()).collect();
        assert!(ids.contains(&"scoop"));
        assert!(ids.contains(&"winget-temp"));
        assert!(ids.contains(&"winget-tmp"));
        assert!(ids.contains(&"winget-cache"));
        assert!(!ids.contains(&"xcode-derived-data"));

        let disabled = BTreeSet::from(["winget".to_owned(), "cargo-registry".to_owned()]);
        let filtered = default_global_targets_for(Platform::Windows, &windows_env(), &disabled, 14);
        let filtered_ids: Vec<&str> = filtered.iter().map(|target| target.id.as_str()).collect();
        assert!(!filtered_ids.contains(&"winget-temp"));
        assert!(!filtered_ids.contains(&"winget-tmp"));
        assert!(!filtered_ids.contains(&"winget-cache"));
        assert!(!filtered_ids.contains(&"cargo-registry-cache"));
        assert!(!filtered_ids.contains(&"cargo-registry-src"));
        assert!(filtered_ids.contains(&"scoop"));
    }

    #[test]
    fn registry_sources_are_cleaned_per_crate_by_their_extraction_marker() {
        let now = SystemTime::now();
        let tree = TempTree::new();
        let index = "registry/src/index.crates.io-1949cf8c6b5b557f";
        let mirror = "registry/src/mirror-0123456789abcdef";
        let files = [
            (format!("{index}/old-crate-1.0.0/src/lib.rs"), 7000),
            (format!("{index}/old-crate-1.0.0/.cargo-ok"), 30),
            (format!("{index}/new-crate-2.0.0/src/lib.rs"), 7000),
            (format!("{index}/new-crate-2.0.0/Cargo.toml"), 7000),
            (format!("{index}/new-crate-2.0.0/.cargo-ok"), 1),
            (format!("{mirror}/other-crate-0.1.0/src/lib.rs"), 7000),
            (format!("{mirror}/other-crate-0.1.0/.cargo-ok"), 20),
            (
                "registry/cache/index.crates.io-1949cf8c6b5b557f/old-crate-1.0.0.crate".to_owned(),
                30,
            ),
        ];
        for (relative, days_ago) in &files {
            let path = tree.file_with(relative, vec![b'a'; 1000]);
            let modified = now.checked_sub(Duration::from_secs(days_ago * 24 * 60 * 60)).unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        tree.file("registry/src/README.txt");
        let env = PlatformEnv {
            vars: BTreeMap::from([("CARGO_HOME".to_owned(), tree.path().to_string_lossy().into_owned())]),
            ..PlatformEnv::default()
        };

        let targets = default_global_targets_for(Platform::current(), &env, &BTreeSet::new(), 7);
        let sources: Vec<CleanTarget> = targets
            .into_iter()
            .filter(|target| target.id == "cargo-registry-src")
            .collect();
        assert_eq!(
            sources.iter().map(|target| target.path.clone()).collect::<Vec<_>>(),
            [tree.join(index), tree.join(mirror)]
        );
        assert!(sources.iter().all(|target| {
            target.granularity == CleanGranularity::Children && target.matches_filter("cargo-registry")
        }));

        let options = CleanOptions::resolve(
            &CliCleanOverrides::default(),
            None,
            &UserCleanConfig::default(),
            None,
            Platform::current(),
            false,
        )
        .unwrap();
        let report = scan_targets(sources, Vec::new(), &options, now);
        let reclaimable: BTreeSet<PathBuf> = report
            .entries
            .iter()
            .flat_map(|entry| {
                entry
                    .reclaimable_entries
                    .iter()
                    .map(|reclaimable| reclaimable.path.clone())
            })
            .collect();
        assert_eq!(
            reclaimable,
            BTreeSet::from([
                tree.join(&format!("{index}/old-crate-1.0.0")),
                tree.join(&format!("{mirror}/other-crate-0.1.0")),
            ])
        );
    }

    #[test]
    fn a_missing_registry_sources_directory_adds_no_source_target() {
        let tree = TempTree::new();
        let env = PlatformEnv {
            vars: BTreeMap::from([("CARGO_HOME".to_owned(), tree.path().to_string_lossy().into_owned())]),
            ..PlatformEnv::default()
        };

        let targets = default_global_targets_for(Platform::current(), &env, &BTreeSet::new(), 7);

        assert!(targets.iter().all(|target| target.id != "cargo-registry-src"));
        assert!(targets.iter().any(|target| target.id == "cargo-registry-cache"));
    }

    #[test]
    fn resolves_linux_defaults_and_respects_gocache_off() {
        let mut env = linux_env();
        env.vars.insert("GOCACHE".to_owned(), "off".to_owned());
        env.vars.insert("XDG_CACHE_HOME".to_owned(), "/var/tmp/xdg".to_owned());

        let targets = default_global_targets_for(Platform::Linux, &env, &BTreeSet::new(), 0);
        let by_id: BTreeMap<&str, &CleanTarget> = targets.iter().map(|target| (target.id.as_str(), target)).collect();
        assert!(!by_id.contains_key("go-build"));
        assert_eq!(by_id["homebrew"].path, PathBuf::from("/var/tmp/xdg/Homebrew"));
        assert_eq!(by_id["ccache"].path, PathBuf::from("/var/tmp/xdg/ccache"));
    }

    #[test]
    fn unsupported_platform_gets_only_the_cross_platform_defaults_in_xdg_directories() {
        let targets = default_global_targets_for(Platform::Unsupported, &linux_env(), &BTreeSet::new(), 7);
        let by_id: BTreeMap<&str, &CleanTarget> = targets.iter().map(|target| (target.id.as_str(), target)).collect();
        assert_eq!(by_id["go-build"].path, PathBuf::from("/home/dev/.cache/go-build"));
        assert_eq!(by_id["ccache"].path, PathBuf::from("/home/dev/.cache/ccache"));
        assert!(!by_id.contains_key("homebrew"));
    }
}

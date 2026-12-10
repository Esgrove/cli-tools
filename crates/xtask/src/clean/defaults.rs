//! Platform-specific default global cache targets for `xtask clean`.
//!
//! Resolves well-known toolchain and package manager caches on macOS, Linux, and Windows,
//! respecting standard environment variable overrides
//! (`GOCACHE`, `CCACHE_DIR`, `CARGO_HOME`, `HOMEBREW_CACHE`, `SCOOP`, `XDG_CACHE_HOME`, `LOCALAPPDATA`, and `TEMP`).
//! Absent directories are skipped later during scanning,
//! and individual defaults can be disabled through `disable_defaults`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::config::{CleanGranularity, CleanTarget, CleanTargetCategory, CleanTargetScope};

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

    /// Return the OS-appropriate user cache root for `os`.
    fn os_cache_root(&self, os: &str) -> Option<PathBuf> {
        match os {
            "macos" => self
                .home_dir
                .as_deref()
                .map(|home| home.join("Library").join("Caches"))
                .or_else(|| self.cache_dir.clone()),
            "windows" => self
                .var("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| self.local_data_dir.clone())
                .or_else(|| self.cache_dir.clone()),
            _ => self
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
        crate::runner::current_os(),
        &PlatformEnv::from_process(),
        disable_defaults,
        default_days,
    )
}

/// Resolve the default global cache targets for `os` using `env`, filtering out entries listed in `disable_defaults`.
#[must_use]
pub fn default_global_targets_for(
    os: &str,
    env: &PlatformEnv,
    disable_defaults: &BTreeSet<String>,
    default_days: u64,
) -> Vec<CleanTarget> {
    let mut targets = Vec::new();
    let cache_root = env.os_cache_root(os);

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
        push_if_enabled(
            &mut targets,
            disable_defaults,
            global_target(
                "cargo-registry-src",
                Some("cargo-registry"),
                "Cargo registry sources",
                CleanTargetCategory::CargoRegistry,
                registry.join("src"),
                CleanGranularity::Files,
                default_days,
            ),
        );
    }

    match os {
        "macos" => add_macos_defaults(&mut targets, env, cache_root.as_deref(), disable_defaults, default_days),
        "windows" => add_windows_defaults(&mut targets, env, disable_defaults, default_days),
        "linux" => add_linux_defaults(&mut targets, env, cache_root.as_deref(), disable_defaults, default_days),
        _ => {}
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
    use super::*;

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

        let targets = default_global_targets_for("macos", &env, &BTreeSet::new(), 7);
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
        let targets = default_global_targets_for("windows", &windows_env(), &BTreeSet::new(), 14);
        let ids: Vec<&str> = targets.iter().map(|target| target.id.as_str()).collect();
        assert!(ids.contains(&"scoop"));
        assert!(ids.contains(&"winget-temp"));
        assert!(ids.contains(&"winget-tmp"));
        assert!(ids.contains(&"winget-cache"));
        assert!(!ids.contains(&"xcode-derived-data"));

        let disabled = BTreeSet::from(["winget".to_owned(), "cargo-registry".to_owned()]);
        let filtered = default_global_targets_for("windows", &windows_env(), &disabled, 14);
        let filtered_ids: Vec<&str> = filtered.iter().map(|target| target.id.as_str()).collect();
        assert!(!filtered_ids.contains(&"winget-temp"));
        assert!(!filtered_ids.contains(&"winget-tmp"));
        assert!(!filtered_ids.contains(&"winget-cache"));
        assert!(!filtered_ids.contains(&"cargo-registry-cache"));
        assert!(!filtered_ids.contains(&"cargo-registry-src"));
        assert!(filtered_ids.contains(&"scoop"));
    }

    #[test]
    fn resolves_linux_defaults_and_respects_gocache_off() {
        let mut env = linux_env();
        env.vars.insert("GOCACHE".to_owned(), "off".to_owned());
        env.vars.insert("XDG_CACHE_HOME".to_owned(), "/var/tmp/xdg".to_owned());

        let targets = default_global_targets_for("linux", &env, &BTreeSet::new(), 0);
        let by_id: BTreeMap<&str, &CleanTarget> = targets.iter().map(|target| (target.id.as_str(), target)).collect();
        assert!(!by_id.contains_key("go-build"));
        assert_eq!(by_id["homebrew"].path, PathBuf::from("/var/tmp/xdg/Homebrew"));
        assert_eq!(by_id["ccache"].path, PathBuf::from("/var/tmp/xdg/ccache"));
    }
}

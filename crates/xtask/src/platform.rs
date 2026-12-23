//! Operating systems that tasks run on, and the `platforms` entries that select them.
//!
//! [`Platform`] is the operating system of a run,
//! and [`PlatformSelector`] is one entry of a `platforms` list in a task file or the user config.
//! They are separate types, since `unix` selects several operating systems
//! and an unsupported operating system cannot be selected at all.

use std::fmt;

use serde::Deserialize;

/// The operating system that the tasks run on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    /// macOS.
    MacOs,
    /// Windows.
    Windows,
    /// Linux.
    Linux,
    /// Any other operating system, which no `platforms` entry or built-in platform condition covers.
    Unsupported,
}

/// One entry of a `platforms` list, which is also a built-in condition with the same name and meaning.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum PlatformSelector {
    /// Only macOS.
    MacOs,
    /// Only Linux.
    Linux,
    /// Only Windows.
    Windows,
    /// Both macOS and Linux.
    Unix,
}

impl Platform {
    /// The operating system this binary was built for.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Unsupported
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MacOs => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Unsupported => "an unsupported platform",
        })
    }
}

impl PlatformSelector {
    /// The selector with the given task file name, or `None` for any other name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "macos" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            "windows" => Some(Self::Windows),
            "unix" => Some(Self::Unix),
            _ => None,
        }
    }

    /// Whether the selector covers `platform`.
    #[must_use]
    pub const fn matches(self, platform: Platform) -> bool {
        match self {
            Self::MacOs => matches!(platform, Platform::MacOs),
            Self::Linux => matches!(platform, Platform::Linux),
            Self::Windows => matches!(platform, Platform::Windows),
            Self::Unix => matches!(platform, Platform::MacOs | Platform::Linux),
        }
    }
}

impl fmt::Display for PlatformSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Unix => "unix",
        })
    }
}

/// Whether a `platforms` list covers `platform`, where an empty list covers every platform.
#[must_use]
pub fn covers_platform(selectors: &[PlatformSelector], platform: Platform) -> bool {
    selectors.is_empty() || selectors.iter().any(|selector| selector.matches(platform))
}

/// The names of a `platforms` list joined with `separator`.
#[must_use]
pub fn join_selectors(selectors: &[PlatformSelector], separator: &str) -> String {
    let names: Vec<String> = selectors.iter().map(ToString::to_string).collect();
    names.join(separator)
}

#[cfg(test)]
mod test_platform {
    use super::*;
    use crate::condition::BUILTIN_CONDITIONS;

    const PLATFORMS: [Platform; 4] = [
        Platform::MacOs,
        Platform::Linux,
        Platform::Windows,
        Platform::Unsupported,
    ];

    const SELECTORS: [PlatformSelector; 4] = [
        PlatformSelector::MacOs,
        PlatformSelector::Linux,
        PlatformSelector::Windows,
        PlatformSelector::Unix,
    ];

    /// A `platforms` list on its own, for parsing it from TOML.
    #[derive(Debug, Deserialize)]
    struct PlatformList {
        platforms: Vec<PlatformSelector>,
    }

    #[test]
    fn selectors_match_their_platforms_only() {
        let matching = |selector: PlatformSelector| PLATFORMS.map(|platform| selector.matches(platform)).to_vec();
        assert_eq!(matching(PlatformSelector::MacOs), [true, false, false, false]);
        assert_eq!(matching(PlatformSelector::Linux), [false, true, false, false]);
        assert_eq!(matching(PlatformSelector::Windows), [false, false, true, false]);
        assert_eq!(matching(PlatformSelector::Unix), [true, true, false, false]);
    }

    #[test]
    fn empty_list_covers_every_platform() {
        for platform in PLATFORMS {
            assert!(covers_platform(&[], platform), "{platform}");
        }
    }

    #[test]
    fn several_selectors_are_alternatives() {
        let selectors = [PlatformSelector::MacOs, PlatformSelector::Windows];
        let covered = PLATFORMS.map(|platform| covers_platform(&selectors, platform));
        assert_eq!(covered, [true, false, true, false]);
    }

    #[test]
    fn names_parse_back_to_their_selectors() {
        for selector in SELECTORS {
            let name = selector.to_string();
            assert_eq!(PlatformSelector::from_name(&name), Some(selector));
            let list: PlatformList = toml::from_str(&format!("platforms = ['{name}']")).unwrap();
            assert_eq!(list.platforms, [selector]);
            assert!(BUILTIN_CONDITIONS.contains(&name.as_str()), "{name}");
        }
    }

    #[test]
    fn rejects_names_that_are_not_selectors() {
        for name in ["beos", "MacOs", "unsupported", ""] {
            assert_eq!(PlatformSelector::from_name(name), None);
            let error = toml::from_str::<PlatformList>(&format!("platforms = ['{name}']"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("`{name}`")), "{error}");
            for selector in SELECTORS {
                assert!(error.contains(&format!("`{selector}`")), "{error}");
            }
        }
    }

    #[test]
    fn joins_selector_names_with_the_separator() {
        assert_eq!(join_selectors(&[], ", "), "");
        assert_eq!(join_selectors(&[PlatformSelector::Unix], ", "), "unix");
        assert_eq!(
            join_selectors(&[PlatformSelector::MacOs, PlatformSelector::Linux], " || "),
            "macos || linux"
        );
    }

    #[test]
    fn current_platform_agrees_with_the_build_target() {
        let current = Platform::current();
        assert_eq!(current == Platform::Windows, cfg!(windows));
        assert_eq!(current == Platform::MacOs, cfg!(target_os = "macos"));
        assert_eq!(current == Platform::Linux, cfg!(target_os = "linux"));
    }
}

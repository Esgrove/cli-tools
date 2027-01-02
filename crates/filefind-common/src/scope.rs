//! Shared path ownership, inclusion, exclusion, and UTF-8 validation rules for filefind.
//!
//! All index writers (the daemon scanner, file watcher, CLI mover, and external tool updater)
//! share these rules so every writer agrees on which volume owns a path,
//! which paths fall inside configured roots, and which entries are excluded.

use std::cell::OnceCell;
use std::cmp::Reverse;
use std::path::Path;

use anyhow::{Result, bail};

use crate::config::DaemonConfig;
use crate::extract_drive_letter_from_str;
use crate::types::IndexedVolume;

/// Recycle bin and system folder names that are never indexed, compared ignoring ASCII case.
const SYSTEM_FOLDER_NAMES: [&str; 5] = [
    "$Recycle.Bin",
    "RECYCLER",
    "System Volume Information",
    "#recycle",
    "@Recycle",
];

/// Combined root and exclusion policy shared across all filefind index writers.
///
/// The roots and rules are normalized once when the scope is built,
/// so build a scope with [`IndexScope::new`] or [`IndexScope::from_daemon_config`]
/// instead of changing the public fields afterwards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexScope {
    /// Configured index roots. An empty list accepts any indexed volume.
    pub roots: Vec<String>,
    /// Directory and path exclusions from `[daemon].exclude`.
    pub exclude: Vec<String>,
    /// Filename glob exclusions from `[daemon].exclude_patterns`.
    pub exclude_patterns: Vec<String>,
    /// The `roots` in the normalized forms the root checks compare, in the same order.
    prepared_roots: Vec<PreparedRoot>,
    /// The non-empty `exclude` rules in their normalized matching forms.
    prepared_exclude: Vec<PreparedExcludeRule>,
    /// The non-empty `exclude_patterns` in their normalized matching forms.
    prepared_globs: Vec<PreparedGlob>,
}

/// An indexed volume's database ID paired with its stored mount point string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeMount {
    /// Database row ID in the `volumes` table.
    pub volume_id: i64,
    /// Stored mount point or root path (for example `C:`, `\\nas\share`, or `/data/a`).
    pub mount_point: String,
    /// Whether the volume is the one mounted there, which a disconnected volume is not.
    pub is_online: bool,
}

/// Ordering key measuring how specific an indexed root is when resolving overlapping roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RootSpecificity {
    /// Number of non-empty path components in the root.
    pub components: usize,
    /// Byte length of the trimmed root string, used as a tie-breaker at equal depth.
    pub length: usize,
}

/// One configured root normalized for the checks of [`is_path_within_root`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedRoot {
    /// Whether the root string is empty, which never contains a path.
    is_empty: bool,
    /// Whether the root uses a Windows drive letter or UNC prefix.
    is_windows_style: bool,
    /// Lowercase root with backslash separators and no trailing backslash.
    windows_form: String,
    /// Root without trailing forward slashes, compared case-sensitively for Unix paths.
    unix_form: String,
    /// Whether the root starts with a forward slash.
    starts_with_slash: bool,
    /// Ranking used to choose the most specific root.
    specificity: RootSpecificity,
}

/// One `[daemon].exclude` rule in both of its normalized forms.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedExcludeRule {
    /// Whether the rule keeps forward slashes and literal backslashes when matching a Unix path.
    allows_unix_form: bool,
    /// Matcher for Unix paths, built from the lowercase rule.
    unix_matcher: ExcludeMatcher,
    /// Matcher for every other path, built from the lowercase rule with backslash separators.
    windows_matcher: ExcludeMatcher,
}

/// One `[daemon].exclude_patterns` glob in both of its normalized forms.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedGlob {
    /// Whether the glob contains a path separator and matches the full path instead of the file name.
    has_separator: bool,
    /// Whether the glob keeps forward slashes and literal backslashes when matching a Unix path.
    allows_unix_form: bool,
    /// Lowercase glob characters.
    lowercase: Vec<char>,
    /// Lowercase glob characters with backslash separators.
    lowercase_backslash: Vec<char>,
}

/// A path being checked, with its normalized forms computed once on first use.
struct PathForms<'a> {
    /// The path as given.
    path: &'a str,
    /// Whether the path uses a Windows drive letter or UNC prefix.
    is_windows_style: bool,
    /// Lowercase path.
    lowercase: OnceCell<String>,
    /// Lowercase path with backslash separators.
    lowercase_backslash: OnceCell<String>,
    /// Characters of the lowercase path.
    lowercase_chars: OnceCell<Vec<char>>,
    /// Characters of the lowercase path with backslash separators.
    lowercase_backslash_chars: OnceCell<Vec<char>>,
    /// Characters of the lowercase final entry name.
    file_name_chars: OnceCell<Vec<char>>,
}

/// How a normalized exclude rule matches a normalized path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExcludeMatcher {
    /// `*suffix` matches paths with a component that ends with the suffix, and so what is below such a directory.
    Suffix {
        /// The text after the wildcard.
        suffix: String,
        /// The separator of this form.
        separator: char,
    },
    /// `*inner*` matches paths containing the inner text.
    Contains(String),
    /// `prefix*` matches paths starting with the prefix.
    Prefix(String),
    /// A rule that starts with a separator matches the path it names and everything below it.
    Rooted {
        /// The rule without trailing separators.
        root: String,
        /// The separator of this form.
        separator: char,
    },
    /// Any other rule matches a run of whole path components, stored without outer separators.
    Components {
        /// The rule without leading or trailing separators.
        run: String,
        /// The separator of this form.
        separator: char,
    },
}

impl IndexScope {
    /// Create a scope with explicit roots, directory exclusions, and filename glob patterns.
    #[must_use]
    pub fn new(roots: Vec<String>, exclude: Vec<String>, exclude_patterns: Vec<String>) -> Self {
        let prepared_roots = roots.iter().map(|root| PreparedRoot::new(root)).collect();
        let prepared_exclude = exclude
            .iter()
            .filter_map(|pattern| PreparedExcludeRule::new(pattern))
            .collect();
        let prepared_globs = exclude_patterns
            .iter()
            .filter_map(|pattern| PreparedGlob::new(pattern))
            .collect();
        Self {
            roots,
            exclude,
            exclude_patterns,
            prepared_roots,
            prepared_exclude,
            prepared_globs,
        }
    }

    /// Build an [`IndexScope`] from the daemon section of a user configuration.
    #[must_use]
    pub fn from_daemon_config(config: &DaemonConfig) -> Self {
        Self::new(
            config.paths.clone(),
            config.exclude.clone(),
            config.exclude_patterns.clone(),
        )
    }

    /// Return whether `path` is excluded by hidden-component rules, recycle bin and system folders,
    /// directory exclusions, or filename globs on `path` or any intermediate ancestor inside `matched_root`.
    #[must_use]
    pub fn is_excluded(&self, path: &str, matched_root: Option<&str>) -> bool {
        if has_hidden_component_within_root(path, matched_root) || has_system_component(path) {
            return true;
        }
        let forms = PathForms::new(path);
        if self.prepared_exclude.iter().any(|rule| rule.matches(&forms)) {
            return true;
        }
        if self.prepared_globs.is_empty() {
            return false;
        }
        if self.prepared_globs.iter().any(|glob| glob.matches(&forms)) {
            return true;
        }
        self.any_ancestor_matches_globs(path, matched_root)
    }

    /// Return whether `path` is inside configured roots (when non-empty) and not excluded.
    #[must_use]
    pub fn is_included(&self, path: &str, volume_mount: Option<&str>) -> bool {
        let matched_root = if self.roots.is_empty() {
            volume_mount
        } else {
            let Some(root) = self.most_specific_root(path) else {
                return false;
            };
            Some(root)
        };
        !self.is_excluded(path, matched_root)
    }

    /// Return whether `entry_path` and every ancestor directory down to `subtree_root` are included by this scope.
    ///
    /// A glob such as `*/Published/secret` excludes that directory even
    /// when a deeper descendant path does not match the glob on its own,
    /// so every intermediate ancestor under `subtree_root` is checked too.
    #[must_use]
    pub fn is_subtree_entry_included(&self, entry_path: &str, subtree_root: &str, volume_mount: Option<&str>) -> bool {
        if !self.is_included(entry_path, volume_mount) {
            return false;
        }
        let unix_path = entry_path.starts_with('/') && !is_windows_style_path(entry_path);
        let trimmed_root = if unix_path {
            subtree_root.trim_end_matches('/')
        } else {
            subtree_root.trim_end_matches(['\\', '/'])
        };
        let root_len = trimmed_root.len();
        let mut cursor = entry_path;
        while cursor.len() > root_len {
            let separator_index = if unix_path {
                cursor.rfind('/')
            } else {
                cursor.rfind(['\\', '/'])
            };
            let Some(separator_index) = separator_index else {
                break;
            };
            if separator_index < root_len {
                break;
            }
            let Some(ancestor) = cursor.get(..separator_index) else {
                break;
            };
            if ancestor.is_empty() {
                break;
            }
            if !self.is_included(ancestor, volume_mount) {
                return false;
            }
            cursor = ancestor;
        }
        true
    }

    /// Return the `exclude` rules that name one directory strictly below `root` by its absolute path.
    ///
    /// A rule inside another returned rule is left out.
    /// Rules that match by name or with a wildcard can exclude any number of directories,
    /// and finding those takes a directory walk, so they are not returned.
    #[must_use]
    pub fn excluded_paths_below(&self, root: &str) -> Vec<&str> {
        let below: Vec<&str> = self
            .exclude
            .iter()
            .map(String::as_str)
            .filter(|rule| {
                Path::new(rule).is_absolute()
                    && !rule.ends_with('*')
                    && is_path_within_root(rule, root)
                    && !is_path_within_root(root, rule)
            })
            .collect();
        below
            .iter()
            .enumerate()
            .filter(|(index, rule)| {
                !below.iter().enumerate().any(|(other_index, other)| {
                    let is_same = is_path_within_root(other, rule);
                    is_path_within_root(rule, other) && (!is_same || other_index < *index)
                })
            })
            .map(|(_, rule)| *rule)
            .collect()
    }

    /// Return the most specific configured root containing `path`, if any.
    #[must_use]
    pub fn most_specific_root(&self, path: &str) -> Option<&str> {
        let forms = PathForms::new(path);
        self.roots
            .iter()
            .zip(&self.prepared_roots)
            .filter(|(_, prepared)| prepared.contains(&forms))
            .max_by_key(|(root, prepared)| (prepared.specificity, root.len()))
            .map(|(root, _)| root.as_str())
    }

    /// Return whether any intermediate ancestor directory strictly beneath `matched_root` matches a configured glob.
    fn any_ancestor_matches_globs(&self, path: &str, matched_root: Option<&str>) -> bool {
        let unix_path = path.starts_with('/') && !is_windows_style_path(path);
        let root_len = matched_root.map_or(0, |root| {
            let trimmed = if unix_path {
                root.trim_end_matches('/')
            } else {
                root.trim_end_matches(['\\', '/'])
            };
            if is_path_within_root(path, root) {
                trimmed.len()
            } else {
                0
            }
        });
        let mut cursor = path;
        while cursor.len() > root_len {
            let separator_index = if unix_path {
                cursor.rfind('/')
            } else {
                cursor.rfind(['\\', '/'])
            };
            let Some(separator_index) = separator_index else {
                break;
            };
            if separator_index <= root_len {
                break;
            }
            let Some(ancestor) = cursor.get(..separator_index) else {
                break;
            };
            if ancestor.is_empty() {
                break;
            }
            let ancestor_forms = PathForms::new(ancestor);
            if self.prepared_globs.iter().any(|glob| glob.matches(&ancestor_forms)) {
                return true;
            }
            cursor = ancestor;
        }
        false
    }
}

impl VolumeMount {
    /// The mount of an indexed volume, or `None` for a volume that is not stored yet.
    #[must_use]
    pub fn from_volume(volume: &IndexedVolume) -> Option<Self> {
        volume.id.map(|volume_id| Self {
            volume_id,
            mount_point: volume.mount_point.clone(),
            is_online: volume.is_online,
        })
    }
}

impl PreparedRoot {
    /// Normalize `root` for repeated containment checks.
    fn new(root: &str) -> Self {
        let lowercase_backslash = root.replace('/', "\\").to_lowercase();
        Self {
            is_empty: root.is_empty(),
            is_windows_style: is_windows_style_path(root),
            windows_form: lowercase_backslash.trim_end_matches('\\').to_string(),
            unix_form: root.trim_end_matches('/').to_string(),
            starts_with_slash: root.starts_with('/'),
            specificity: root_specificity(root),
        }
    }

    /// Return whether the path equals this root or lies inside it, with the rules of [`is_path_within_root`].
    fn contains(&self, path: &PathForms<'_>) -> bool {
        if self.is_empty {
            return false;
        }

        if self.is_windows_style || path.is_windows_style {
            if self.windows_form.is_empty() {
                return false;
            }
            return is_within_normalized_root(path.lowercase_backslash(), &self.windows_form, '\\');
        }

        if cfg!(windows) {
            let normalized_path = path.lowercase_backslash();
            if self.windows_form.is_empty() {
                return normalized_path.starts_with('\\');
            }
            return is_within_normalized_root(normalized_path, &self.windows_form, '\\');
        }

        if self.unix_form.is_empty() {
            return self.starts_with_slash && path.path.starts_with('/');
        }
        is_within_normalized_root(path.path, &self.unix_form, '/')
    }
}

impl PreparedExcludeRule {
    /// Normalize a `[daemon].exclude` rule, returning `None` for an empty rule that never matches.
    fn new(pattern: &str) -> Option<Self> {
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            allows_unix_form: !is_windows_style_path(pattern) && !pattern.contains('\\'),
            unix_matcher: ExcludeMatcher::new(&pattern.to_lowercase(), '/'),
            windows_matcher: ExcludeMatcher::new(&pattern.replace('/', "\\").to_lowercase(), '\\'),
        })
    }

    /// Return whether the rule matches the path.
    ///
    /// A Unix path keeps its literal backslashes unless the rule itself is Windows style or contains a backslash.
    fn matches(&self, path: &PathForms<'_>) -> bool {
        if self.allows_unix_form && path.path.starts_with('/') {
            self.unix_matcher.matches(path.lowercase())
        } else {
            self.windows_matcher.matches(path.lowercase_backslash())
        }
    }
}

impl PreparedGlob {
    /// Normalize a `[daemon].exclude_patterns` glob, returning `None` for an empty glob that never matches.
    fn new(pattern: &str) -> Option<Self> {
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            has_separator: pattern.contains('/') || pattern.contains('\\'),
            allows_unix_form: !is_windows_style_path(pattern) && !pattern.contains('\\'),
            lowercase: pattern.to_lowercase().chars().collect(),
            lowercase_backslash: pattern.replace('/', "\\").to_lowercase().chars().collect(),
        })
    }

    /// Return whether the glob matches the file name, or the full path when the glob has a separator.
    fn matches(&self, path: &PathForms<'_>) -> bool {
        if !self.has_separator {
            return glob_matches(path.file_name_chars(), &self.lowercase);
        }
        let unix_path = path.path.starts_with('/') && !path.is_windows_style;
        if unix_path && self.allows_unix_form {
            glob_matches(path.lowercase_chars(), &self.lowercase)
        } else {
            glob_matches(path.lowercase_backslash_chars(), &self.lowercase_backslash)
        }
    }
}

impl<'a> PathForms<'a> {
    /// Start a path check, computing only whether the path is Windows style.
    fn new(path: &'a str) -> Self {
        Self {
            path,
            is_windows_style: is_windows_style_path(path),
            lowercase: OnceCell::new(),
            lowercase_backslash: OnceCell::new(),
            lowercase_chars: OnceCell::new(),
            lowercase_backslash_chars: OnceCell::new(),
            file_name_chars: OnceCell::new(),
        }
    }

    /// Lowercase path.
    fn lowercase(&self) -> &str {
        self.lowercase.get_or_init(|| self.path.to_lowercase())
    }

    /// Lowercase path with backslash separators.
    fn lowercase_backslash(&self) -> &str {
        self.lowercase_backslash
            .get_or_init(|| self.path.replace('/', "\\").to_lowercase())
    }

    /// Characters of the lowercase path.
    fn lowercase_chars(&self) -> &[char] {
        self.lowercase_chars.get_or_init(|| self.lowercase().chars().collect())
    }

    /// Characters of the lowercase path with backslash separators.
    fn lowercase_backslash_chars(&self) -> &[char] {
        self.lowercase_backslash_chars
            .get_or_init(|| self.lowercase_backslash().chars().collect())
    }

    /// Characters of the lowercase final entry name.
    fn file_name_chars(&self) -> &[char] {
        self.file_name_chars
            .get_or_init(|| extract_entry_name(self.path).to_lowercase().chars().collect())
    }
}

impl ExcludeMatcher {
    /// Classify a normalized rule by its leading and trailing `*` wildcards.
    fn new(normalized_pattern: &str, separator: char) -> Self {
        if let Some(rest) = normalized_pattern.strip_prefix('*') {
            return rest.strip_suffix('*').map_or_else(
                || Self::Suffix {
                    suffix: rest.to_string(),
                    separator,
                },
                |inner| Self::Contains(inner.to_string()),
            );
        }
        if let Some(prefix) = normalized_pattern.strip_suffix('*') {
            return Self::Prefix(prefix.to_string());
        }
        let run = normalized_pattern.trim_matches(separator);
        if normalized_pattern.starts_with(separator) && !run.is_empty() {
            return Self::Rooted {
                root: normalized_pattern.trim_end_matches(separator).to_string(),
                separator,
            };
        }
        Self::Components {
            run: run.to_string(),
            separator,
        }
    }

    /// Return whether the matcher matches a path normalized the same way as the rule.
    fn matches(&self, normalized_path: &str) -> bool {
        match self {
            Self::Suffix { suffix, separator } => ends_a_component(normalized_path, suffix, *separator),
            Self::Contains(inner) => normalized_path.contains(inner.as_str()),
            Self::Prefix(prefix) => normalized_path.starts_with(prefix.as_str()),
            Self::Rooted { root, separator } => {
                is_within_normalized_root(path_from_root(normalized_path, *separator), root, *separator)
            }
            Self::Components { run, separator } => contains_component_run(normalized_path, run, *separator),
        }
    }
}

/// Convert `path` into a UTF-8 string slice, rejecting unrepresentable Unix byte sequences.
///
/// The index schema stores paths as UTF-8 `TEXT`, so callers skip and report non-UTF-8 paths
/// rather than acting on a lossy replacement key.
///
/// # Errors
/// Returns an error if `path` contains invalid UTF-8 bytes.
pub fn path_to_utf8(path: &Path) -> Result<&str> {
    match path.to_str() {
        Some(text) => Ok(text),
        None => bail!(
            "Path is not valid UTF-8 and cannot be stored in the index: {}",
            path.display()
        ),
    }
}

/// Return whether `path` uses a Windows drive letter or UNC prefix.
#[must_use]
pub fn is_windows_style_path(path: &str) -> bool {
    path.starts_with(r"\\") || extract_drive_letter_from_str(path).is_some()
}

/// Return whether `path` is a Unix-style absolute path where `\` is a literal filename character.
#[must_use]
pub fn is_unix_path_key(path: &str) -> bool {
    path.starts_with('/') && !is_windows_style_path(path)
}

/// Return whether `path` equals `root` or lies strictly inside it on a component boundary.
///
/// Windows-style roots compare case-insensitively and treat `/` and `\` equivalently.
/// On Windows, rooted paths without a drive (such as `\data`) follow the same rules.
/// Elsewhere, Unix roots compare case-sensitively and never treat a literal `\` as a directory separator.
#[must_use]
pub fn is_path_within_root(path: &str, root: &str) -> bool {
    if root.is_empty() {
        return false;
    }

    if is_windows_style_path(root) || is_windows_style_path(path) {
        let normalized_path = path.replace('/', "\\").to_lowercase();
        let normalized_root = root.replace('/', "\\").to_lowercase();
        let trimmed_root = normalized_root.trim_end_matches('\\');
        if trimmed_root.is_empty() {
            return false;
        }
        return normalized_path == trimmed_root
            || normalized_path
                .strip_prefix(trimmed_root)
                .is_some_and(|remainder| remainder.starts_with('\\'));
    }

    if cfg!(windows) {
        let normalized_path = path.replace('/', "\\").to_lowercase();
        let normalized_root = root.replace('/', "\\").to_lowercase();
        let trimmed_root = normalized_root.trim_end_matches('\\');
        if trimmed_root.is_empty() {
            return normalized_path.starts_with('\\');
        }
        return normalized_path == trimmed_root
            || normalized_path
                .strip_prefix(trimmed_root)
                .is_some_and(|remainder| remainder.starts_with('\\'));
    }

    let trimmed_root = root.trim_end_matches('/');
    if trimmed_root.is_empty() {
        return root.starts_with('/') && path.starts_with('/');
    }
    path == trimmed_root
        || path
            .strip_prefix(trimmed_root)
            .is_some_and(|remainder| remainder.starts_with('/'))
}

/// Rank a root's specificity for deterministic ownership.
///
/// Deeper roots always win over shallower ancestors
/// (for example `/data/sub` over `/data` over `/`, and `C:\Users` over `C:`).
#[must_use]
pub fn root_specificity(root: &str) -> RootSpecificity {
    if is_windows_style_path(root) || cfg!(windows) {
        let normalized = root.replace('/', "\\");
        let trimmed = normalized.trim_end_matches('\\');
        if trimmed.is_empty() {
            return RootSpecificity {
                components: 0,
                length: 0,
            };
        }
        let components = trimmed.split('\\').filter(|part| !part.is_empty()).count();
        return RootSpecificity {
            components,
            length: trimmed.len(),
        };
    }

    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() {
        return RootSpecificity {
            components: 0,
            length: 0,
        };
    }
    let components = trimmed.split('/').filter(|part| !part.is_empty()).count();
    RootSpecificity {
        components,
        length: trimmed.len(),
    }
}

/// Find the most specific indexed volume mount containing `path`.
///
/// Overlapping roots resolve deterministically to the deepest mount point,
/// breaking exact ties in favor of an online volume and then by the lowest volume ID.
#[must_use]
pub fn find_most_specific_volume<'a>(path: &str, volumes: &'a [VolumeMount]) -> Option<&'a VolumeMount> {
    volumes
        .iter()
        .filter(|volume| is_path_within_root(path, &volume.mount_point))
        .max_by_key(|volume| {
            (
                root_specificity(&volume.mount_point),
                volume.is_online,
                Reverse(volume.volume_id),
            )
        })
}

/// Find the most specific volume ID for `path` from a slice of [`IndexedVolume`] records.
#[must_use]
pub fn find_volume_id_for_path(path: &str, volumes: &[IndexedVolume]) -> Option<i64> {
    volumes
        .iter()
        .filter(|volume| volume.id.is_some() && is_path_within_root(path, &volume.mount_point))
        .max_by_key(|volume| {
            (
                root_specificity(&volume.mount_point),
                volume.is_online,
                Reverse(volume.id.unwrap_or(i64::MAX)),
            )
        })
        .and_then(|volume| volume.id)
}

/// Check whether `path` matches any directory or path exclusion rule from `[daemon].exclude`.
///
/// Supports `*suffix`, `prefix*`, `*contains*`, and whole-component or multi-component paths.
/// Literal backslashes inside Unix filenames are preserved when matching non-Windows rules.
#[must_use]
pub fn matches_exclude_rules(path: &str, exclude: &[String]) -> bool {
    if exclude.is_empty() {
        return false;
    }
    let forms = PathForms::new(path);
    exclude
        .iter()
        .filter_map(|pattern| PreparedExcludeRule::new(pattern))
        .any(|rule| rule.matches(&forms))
}

/// Check whether `path` matches any glob pattern from `[daemon].exclude_patterns`.
///
/// Patterns without path separators match against the entry's filename (for example `*.tmp`, `~$*`, `Thumbs.db`).
/// Patterns containing a path separator match against the full path.
#[must_use]
pub fn matches_exclude_globs(path: &str, exclude_patterns: &[String]) -> bool {
    if exclude_patterns.is_empty() {
        return false;
    }
    let forms = PathForms::new(path);
    exclude_patterns
        .iter()
        .filter_map(|pattern| PreparedGlob::new(pattern))
        .any(|glob| glob.matches(&forms))
}

/// Return whether `path` has a dot-prefixed hidden component inside `matched_root`.
///
/// Components above `matched_root` are ignored so roots under a hidden parent directory stay indexable.
/// Names starting with `.tmp` are permitted so temporary test directories are not skipped.
#[must_use]
pub fn has_hidden_component_within_root(path: &str, matched_root: Option<&str>) -> bool {
    let relative = match matched_root {
        Some(root) if is_path_within_root(path, root) => relative_suffix_after_root(path, root),
        _ => extract_entry_name(path),
    };
    if relative.is_empty() {
        return false;
    }

    let separator = if is_windows_style_path(path) || cfg!(windows) {
        '\\'
    } else {
        '/'
    };
    let normalized = if separator == '\\' {
        relative.replace('/', "\\")
    } else {
        relative.to_string()
    };

    normalized
        .split(separator)
        .filter(|component| !component.is_empty())
        .any(|component| component.starts_with('.') && !component.starts_with(".tmp"))
}

/// Return whether `path` has a recycle bin or system folder component, which is never indexed.
///
/// Matches the Windows `$Recycle.Bin`, `RECYCLER`, and `System Volume Information` folders in any letter case,
/// and the `#recycle` and `@Recycle` folders of NAS shares.
/// Names that only contain such a word, like "Recycle Bin Kit.adg", do not match.
#[must_use]
pub fn has_system_component(path: &str) -> bool {
    path.split(['\\', '/']).any(|component| {
        SYSTEM_FOLDER_NAMES
            .iter()
            .any(|name| component.eq_ignore_ascii_case(name))
    })
}

/// Extract the final entry name from `path`, respecting platform separators.
#[must_use]
pub fn extract_entry_name(path: &str) -> &str {
    if is_windows_style_path(path) || cfg!(windows) {
        path.rsplit(['\\', '/']).next().unwrap_or(path)
    } else {
        path.rsplit('/').next().unwrap_or(path)
    }
}

/// Extract the relative portion of `path` strictly after `root`.
///
/// Windows-style roots are matched component by component in lowercase,
/// so slicing stays on valid boundaries in `path` even when case folding changes UTF-8 byte lengths.
fn relative_suffix_after_root<'a>(path: &'a str, root: &str) -> &'a str {
    if is_windows_style_path(root) || is_windows_style_path(path) || cfg!(windows) {
        let trimmed_root = root.trim_end_matches(['\\', '/']);
        if trimmed_root.is_empty() {
            return path.trim_start_matches(['\\', '/']);
        }
        let mut remaining = path;
        for root_component in trimmed_root.split(['\\', '/']) {
            let (path_component, rest) = remaining.find(['\\', '/']).map_or((remaining, ""), |separator_index| {
                (
                    remaining.get(..separator_index).unwrap_or_default(),
                    remaining.get(separator_index + 1..).unwrap_or_default(),
                )
            });
            if path_component.to_lowercase() != root_component.to_lowercase() {
                return "";
            }
            remaining = rest;
        }
        return remaining.trim_start_matches(['\\', '/']);
    }

    let trimmed_root = root.trim_end_matches('/');
    if trimmed_root.is_empty() {
        return path.trim_start_matches('/');
    }
    path.strip_prefix(trimmed_root)
        .unwrap_or_default()
        .trim_start_matches('/')
}

/// Return whether `path` equals `root` or continues past it with `separator`.
///
/// Both strings are already normalized the same way, and `root` has no trailing separator.
fn is_within_normalized_root(path: &str, root: &str, separator: char) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|remainder| remainder.starts_with(separator))
}

/// Return whether `run` appears in `path` as a sequence of whole components separated by `separator`.
///
/// Gives the same result as adding one separator at each end of both strings,
/// then checking whether the bounded path contains the bounded run.
/// Overlapping occurrences are checked, so a run that repeats a component still finds a later bounded match.
fn contains_component_run(path: &str, run: &str, separator: char) -> bool {
    let trimmed_path = path.trim_matches(separator);
    if run.is_empty() {
        let doubled_separator = if separator == '/' { "//" } else { "\\\\" };
        return trimmed_path.is_empty() || trimmed_path.contains(doubled_separator);
    }

    let mut search_start = 0;
    while let Some(offset) = trimmed_path.get(search_start..).and_then(|rest| rest.find(run)) {
        let start = search_start + offset;
        let end = start + run.len();
        let bounded_before = trimmed_path
            .get(..start)
            .is_some_and(|before| before.is_empty() || before.ends_with(separator));
        let bounded_after = trimmed_path
            .get(end..)
            .is_some_and(|after| after.is_empty() || after.starts_with(separator));
        if bounded_before && bounded_after {
            return true;
        }
        search_start = start + run.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Return `path` without the drive letter in front of its root, since a rule such as `\\data` names no drive.
fn path_from_root(path: &str, separator: char) -> &str {
    match path.split_once(':') {
        Some((drive, rest)) if separator == '\\' && drive.len() == 1 && rest.starts_with(separator) => rest,
        _ => path,
    }
}

/// Return whether `suffix` occurs in `path` at the end or directly before a separator.
fn ends_a_component(path: &str, suffix: &str, separator: char) -> bool {
    if path.ends_with(suffix) {
        return true;
    }
    let mut search_start = 0;
    while let Some(offset) = path.get(search_start..).and_then(|rest| rest.find(suffix)) {
        let start = search_start + offset;
        if path
            .get(start + suffix.len()..)
            .is_some_and(|after| after.starts_with(separator))
        {
            return true;
        }
        search_start = start + suffix.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Match `text` against a simple `*` and `?` glob `pattern`, both given as characters.
fn glob_matches(text_chars: &[char], pattern_chars: &[char]) -> bool {
    let mut text_index = 0;
    let mut pattern_index = 0;
    let mut star_pattern_index: Option<usize> = None;
    let mut star_text_index = 0;

    while text_index < text_chars.len() {
        if let Some(&pattern_char) = pattern_chars.get(pattern_index)
            && (pattern_char == '?' || pattern_chars.get(pattern_index) == text_chars.get(text_index))
        {
            text_index += 1;
            pattern_index += 1;
        } else if pattern_chars.get(pattern_index) == Some(&'*') {
            star_pattern_index = Some(pattern_index);
            star_text_index = text_index;
            pattern_index += 1;
        } else if let Some(star_index) = star_pattern_index {
            pattern_index = star_index + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }

    while pattern_chars.get(pattern_index) == Some(&'*') {
        pattern_index += 1;
    }

    pattern_index == pattern_chars.len()
}

#[cfg(test)]
mod test_scope_roots {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn unix_roots_respect_component_boundaries_case_and_literal_backslashes() {
        assert!(is_path_within_root("/data/a/file.txt", "/data/a"));
        assert!(is_path_within_root("/data/a/file.txt", "/data/a/"));
        assert!(is_path_within_root("/data/a", "/data/a"));
        assert!(!is_path_within_root("/data/a-extra/file.txt", "/data/a"));
        assert!(!is_path_within_root("/data/A/file.txt", "/data/a"));
        assert!(is_path_within_root("/data/foo\\bar", "/data"));
        assert!(!is_path_within_root("/data/foo\\bar", "/data/foo"));
        assert!(is_path_within_root("/anything", "/"));
    }

    #[cfg(windows)]
    #[test]
    fn rooted_windows_paths_compare_case_insensitively_with_either_separator() {
        assert!(is_path_within_root("/data/a/file.txt", "/data/a"));
        assert!(is_path_within_root("/data/a/file.txt", "/data/a/"));
        assert!(is_path_within_root("/data/a", "/data/a"));
        assert!(!is_path_within_root("/data/a-extra/file.txt", "/data/a"));
        assert!(is_path_within_root("/data/A/file.txt", "/data/a"));
        assert!(is_path_within_root(r"\data\a\file.txt", "/data/a"));
        assert!(is_path_within_root("/data/foo\\bar", "/data/foo"));
        assert!(is_path_within_root("/anything", "/"));
    }

    #[test]
    fn windows_roots_handle_drives_and_unc_shares_case_insensitively() {
        assert!(is_path_within_root(r"C:\Users\file.txt", "C:"));
        assert!(is_path_within_root(r"c:\users\file.txt", r"C:\Users"));
        assert!(!is_path_within_root(r"C:\UsersExtra\file.txt", r"C:\Users"));
        assert!(is_path_within_root(r"\\nas\share\a.mkv", r"\\NAS\SHARE"));
        assert!(!is_path_within_root(r"\\nas\shared\a.mkv", r"\\nas\share"));
    }

    #[test]
    fn overlapping_roots_resolve_deterministically_to_deepest_owner() {
        let volumes = vec![
            VolumeMount {
                volume_id: 1,
                mount_point: "/".to_string(),
                is_online: true,
            },
            VolumeMount {
                volume_id: 2,
                mount_point: "/data".to_string(),
                is_online: true,
            },
            VolumeMount {
                volume_id: 3,
                mount_point: "/data/sub".to_string(),
                is_online: true,
            },
            VolumeMount {
                volume_id: 4,
                mount_point: "/data/other".to_string(),
                is_online: true,
            },
        ];

        assert_eq!(
            find_most_specific_volume("/data/sub/a.txt", &volumes),
            Some(&volumes[2])
        );
        assert_eq!(find_most_specific_volume("/data/top.txt", &volumes), Some(&volumes[1]));
        assert_eq!(
            find_most_specific_volume("/data/other/b.txt", &volumes),
            Some(&volumes[3])
        );
        assert_eq!(
            find_most_specific_volume("/data/sub-sibling/c.txt", &volumes),
            Some(&volumes[1])
        );
        assert_eq!(find_most_specific_volume("/etc/hosts", &volumes), Some(&volumes[0]));
    }

    #[test]
    fn two_unc_shares_do_not_collide() {
        let volumes = vec![
            VolumeMount {
                volume_id: 10,
                mount_point: r"\\nas\media".to_string(),
                is_online: true,
            },
            VolumeMount {
                volume_id: 20,
                mount_point: r"\\nas\backup".to_string(),
                is_online: true,
            },
        ];

        assert_eq!(
            find_most_specific_volume(r"\\nas\media\movie.mkv", &volumes),
            Some(&volumes[0])
        );
        assert_eq!(
            find_most_specific_volume(r"\\nas\backup\archive.tar", &volumes),
            Some(&volumes[1])
        );
        assert_eq!(find_most_specific_volume(r"\\nas\other\x.txt", &volumes), None);
    }
}

#[cfg(test)]
mod test_volumes_at_one_mount_point {
    use super::*;
    use crate::types::VolumeType;

    #[test]
    fn online_volume_wins_a_tie() {
        let mount = |volume_id, mount_point: &str, is_online| VolumeMount {
            volume_id,
            mount_point: mount_point.to_string(),
            is_online,
        };
        let volumes = [mount(1, "E:", false), mount(2, "E:\\", true), mount(3, "E:", true)];

        assert_eq!(
            find_most_specific_volume(r"E:\a.txt", &volumes),
            Some(&volumes[1]),
            "the lowest id among the online volumes"
        );
        assert_eq!(find_most_specific_volume(r"E:\a.txt", &volumes[..1]), Some(&volumes[0]));

        let indexed: Vec<IndexedVolume> = volumes
            .iter()
            .map(|volume| IndexedVolume {
                id: Some(volume.volume_id),
                is_online: volume.is_online,
                ..IndexedVolume::new(
                    volume.volume_id.to_string(),
                    volume.mount_point.clone(),
                    VolumeType::Ntfs,
                )
            })
            .collect();
        assert_eq!(find_volume_id_for_path(r"E:\a.txt", &indexed), Some(2));
    }

    #[test]
    fn deeper_offline_volume_still_owns_its_paths() {
        let volumes = [
            VolumeMount {
                volume_id: 1,
                mount_point: "E:".to_string(),
                is_online: true,
            },
            VolumeMount {
                volume_id: 2,
                mount_point: r"E:\Photos".to_string(),
                is_online: false,
            },
        ];

        assert_eq!(
            find_most_specific_volume(r"E:\Photos\a.jpg", &volumes),
            Some(&volumes[1])
        );
    }
}

#[cfg(test)]
mod test_scope_exclusions {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;

    #[test]
    fn excluded_paths_below_a_root_name_only_the_outermost_directories_once() {
        let root = std::env::temp_dir().join("root");
        let path = |name: &str| root.join(name).to_string_lossy().into_owned();
        let rules = [
            "skipped/nested/deeper",
            "skipped/nested",
            "skipped",
            "other",
            "skipped",
            "other/*",
        ];
        let mut exclude: Vec<String> = rules.iter().map(|rule| path(rule)).collect();
        exclude.extend(["node_modules".to_string(), root.to_string_lossy().into_owned()]);
        let scope = IndexScope::new(Vec::new(), exclude, Vec::new());

        assert_eq!(
            scope.excluded_paths_below(&root.to_string_lossy()),
            [path("skipped"), path("other")]
        );
    }

    #[test]
    fn applies_exclude_globs_hidden_components_and_unix_literal_backslashes() {
        let scope = IndexScope::new(
            vec!["/Users/me/.hidden_parent/work".to_string()],
            vec!["node_modules".to_string(), "foo".to_string()],
            vec!["*.tmp".to_string(), "~$*".to_string(), "Thumbs.db".to_string()],
        );

        assert!(scope.is_included("/Users/me/.hidden_parent/work/main.rs", None));
        assert!(scope.is_included("/Users/me/.hidden_parent/work/foo\\bar", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/draft.tmp", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/~$report.docx", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/Thumbs.db", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/.git/config", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/.hidden.nfo", None));
        assert!(!scope.is_included("/Users/me/.hidden_parent/work/node_modules/pkg.js", None));
        assert!(!scope.is_included("/Users/me/outside/main.rs", None));
    }

    #[test]
    fn recycle_bins_and_system_folders_are_always_excluded() {
        let scope = IndexScope::new(
            vec![
                "D:".to_string(),
                "Z:\\DATA".to_string(),
                "\\\\nas\\share".to_string(),
                "/data".to_string(),
            ],
            Vec::new(),
            Vec::new(),
        );

        assert!(!scope.is_included("D:\\$RECYCLE.BIN\\S-1-5-21-1-2-3-1001\\$RX4Q2ZB.mkv", None));
        assert!(!scope.is_included("D:\\$Recycle.Bin", None));
        assert!(!scope.is_included("D:\\RECYCLER\\movie.mkv", None));
        assert!(!scope.is_included("D:\\System Volume Information\\tracking.log", None));
        assert!(!scope.is_included("Z:\\DATA\\#recycle\\Photos\\beach.jpg", None));
        assert!(!scope.is_included("\\\\nas\\share\\@Recycle\\movie.mkv", None));
        assert!(!scope.is_included("/data/#recycle/movie.mkv", None));

        assert!(scope.is_included("D:\\Media\\Recycle Bin Kit.adg", None));
        assert!(scope.is_included("D:\\Media\\#recycled songs\\track.flac", None));
        assert!(scope.is_included("Z:\\DATA\\Photos\\recycle\\beach.jpg", None));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_unix_paths() {
        let bad_path = Path::new(OsStr::from_bytes(b"/data/bad-\xff-name.txt"));
        assert!(path_to_utf8(bad_path).is_err());
        assert_eq!(path_to_utf8(Path::new("/data/valid.txt")).unwrap(), "/data/valid.txt");
    }
}

#[cfg(test)]
mod test_scope_prepared_rules {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    fn build_scope(roots: &[&str], exclude: &[&str], exclude_patterns: &[&str]) -> IndexScope {
        IndexScope::new(strings(roots), strings(exclude), strings(exclude_patterns))
    }

    #[test]
    fn roots_match_mixed_separators() {
        let scope = build_scope(&[r"C:\Users\me"], &[], &[]);
        assert_eq!(scope.most_specific_root("C:/Users/me/file.txt"), Some(r"C:\Users\me"));
        assert_eq!(
            scope.most_specific_root(r"C:\Users/me\sub/file.txt"),
            Some(r"C:\Users\me")
        );
        let forward_root = scope_with_root("C:/Data/Sub");
        assert_eq!(forward_root.most_specific_root(r"C:\Data\Sub\x"), Some("C:/Data/Sub"));
    }

    fn scope_with_root(root: &str) -> IndexScope {
        build_scope(&[root], &[], &[])
    }

    #[test]
    fn roots_match_case_insensitively_on_windows_paths() {
        let scope = build_scope(&[r"C:\Users\Me", r"\\NAS\Share"], &[], &[]);
        assert_eq!(scope.most_specific_root(r"c:\users\me\a.txt"), Some(r"C:\Users\Me"));
        assert_eq!(scope.most_specific_root(r"\\nas\share\movie.mkv"), Some(r"\\NAS\Share"));
        assert_eq!(scope.most_specific_root(r"c:\users\meta\a.txt"), None);
    }

    #[test]
    fn roots_with_trailing_separators_match_their_subtree() {
        let scope = build_scope(&[r"D:\Media\", "E:/Photos/"], &[], &[]);
        assert_eq!(scope.most_specific_root(r"D:\Media"), Some(r"D:\Media\"));
        assert_eq!(scope.most_specific_root(r"D:\Media\film.mkv"), Some(r"D:\Media\"));
        assert_eq!(scope.most_specific_root(r"D:\MediaExtra\film.mkv"), None);
        assert_eq!(scope.most_specific_root(r"E:\Photos\a.jpg"), Some("E:/Photos/"));
    }

    #[test]
    fn deepest_root_wins_and_ties_keep_the_longest() {
        let scope = build_scope(&["C:", r"C:\Users", r"C:\Users\me", r"c:\users\me\"], &[], &[]);
        assert_eq!(scope.most_specific_root(r"C:\Users\me\a.txt"), Some(r"c:\users\me\"));
        assert_eq!(scope.most_specific_root(r"C:\Users\other\a.txt"), Some(r"C:\Users"));
        assert_eq!(scope.most_specific_root(r"C:\Windows\a.txt"), Some("C:"));
        assert_eq!(scope.most_specific_root(r"D:\a.txt"), None);
    }

    #[test]
    fn empty_and_separator_only_roots() {
        let scope = build_scope(&["", r"\"], &[], &[]);
        assert_eq!(scope.most_specific_root(r"C:\a.txt"), None);
        let unix = scope_with_root("/");
        assert_eq!(unix.most_specific_root("/data/a.txt"), Some("/"));
    }

    #[test]
    fn unix_roots_respect_component_boundaries() {
        let scope = build_scope(&["/data/a", "/data/a/b/"], &[], &[]);
        assert_eq!(scope.most_specific_root("/data/a/file.txt"), Some("/data/a"));
        assert_eq!(scope.most_specific_root("/data/a/b/file.txt"), Some("/data/a/b/"));
        assert_eq!(scope.most_specific_root("/data/a-extra/file.txt"), None);
    }

    #[test]
    fn bounded_exclusions_match_whole_components_only() {
        let scope = build_scope(&[], &["foo", r"C:\Data\Skip", "multi/part"], &[]);
        assert!(scope.is_excluded(r"C:\x\foo\bar.txt", None));
        assert!(scope.is_excluded(r"C:\x\FOO", None));
        assert!(!scope.is_excluded(r"C:\x\foobar\a.txt", None));
        assert!(!scope.is_excluded(r"C:\x\barfoo\a.txt", None));
        assert!(scope.is_excluded(r"c:/data/skip/a.txt", None));
        assert!(!scope.is_excluded(r"C:\Data\Skipped\a.txt", None));
        assert!(scope.is_excluded(r"C:\multi\part\a.txt", None));
        assert!(!scope.is_excluded(r"C:\multi\partial\a.txt", None));
        assert!(scope.is_excluded("/home/foo/a.txt", None));
        assert!(!scope.is_excluded("/home/foobar/a.txt", None));
        assert!(scope.is_excluded("/home/multi/part/a.txt", None));
    }

    #[test]
    fn bounded_exclusions_find_overlapping_occurrences() {
        let scope = build_scope(&[], &[r"a\a"], &[]);
        assert!(scope.is_excluded(r"C:\ba\a\a", None));
        assert!(!scope.is_excluded(r"C:\ba\ab", None));
    }

    #[test]
    fn separator_only_exclusion_matches_doubled_separators() {
        let scope = build_scope(&[], &[r"\"], &[]);
        assert!(scope.is_excluded(r"C:\a\\b", None));
        assert!(!scope.is_excluded(r"C:\a\b", None));
        assert!(scope.is_excluded(r"\", None));
    }

    #[test]
    fn wildcard_exclusions_match_prefix_suffix_and_contains() {
        let scope = build_scope(&[], &["*.bak", "c:/temp*", "*cache*"], &[]);
        assert!(scope.is_excluded(r"C:\x\file.BAK", None));
        assert!(scope.is_excluded(r"C:\Temp\file.txt", None));
        assert!(scope.is_excluded(r"C:\TempFiles", None));
        assert!(scope.is_excluded(r"C:\x\MyCache\a", None));
        assert!(!scope.is_excluded(r"C:\x\file.txt", None));
        let star = scope_with_exclude("*");
        assert!(star.is_excluded(r"C:\anything", None));
        let double_star = scope_with_exclude("**");
        assert!(double_star.is_excluded(r"C:\anything", None));
    }

    #[test]
    fn exclusions_that_start_with_a_separator_match_only_from_the_root() {
        let unix = scope_with_exclude("/data/cache");
        for path in ["/data/cache", "/data/cache/x", "/DATA/Cache/x/y"] {
            assert!(unix.is_excluded(path, None), "{path}");
        }
        for path in ["/backup/data/cache/x", "/data/cached/x", "/data"] {
            assert!(!unix.is_excluded(path, None), "{path}");
        }

        let share = scope_with_exclude(r"\\nas\media\skip\");
        for path in [r"\\nas\media\skip", r"\\NAS\media\Skip\x", "//nas/media/skip/x"] {
            assert!(share.is_excluded(path, None), "{path}");
        }
        for path in [
            r"\\other\backup\nas\media\skip\x",
            r"C:\nas\media\skip\x",
            r"\\nas\media\skipped",
        ] {
            assert!(!share.is_excluded(path, None), "{path}");
        }

        // A rooted path without a drive is that path on every drive.
        let rooted = scope_with_exclude(r"\data\cache");
        assert!(rooted.is_excluded(r"D:\Data\Cache\x", None));
        assert!(!rooted.is_excluded(r"D:\backup\data\cache\x", None));

        let name = scope_with_exclude("cache");
        for path in ["/cache/x", "/backup/data/cache/x", r"C:\a\b\cache"] {
            assert!(name.is_excluded(path, None), "{path}");
        }
    }

    #[test]
    fn suffix_exclusions_match_everything_below_a_matching_directory() {
        for (rule, directory, sibling) in [
            ("*.bak", r"C:\x\dir.bak", r"C:\x\dir.bak.old"),
            (
                "*.photoslibrary",
                r"C:\x\Trip.photoslibrary",
                r"C:\x\Trip.photoslibrary2",
            ),
            (r"*\node_modules", r"C:\x\node_modules", r"C:\x\node_modules_old"),
            ("*.bak", "/x/dir.bak", "/x/dir.bak.old"),
            ("*.photoslibrary", "/x/Trip.photoslibrary", "/x/Trip.photoslibrary2"),
            ("*/node_modules", "/x/node_modules", "/x/node_modules_old"),
        ] {
            let scope = scope_with_exclude(rule);
            let separator = if directory.starts_with('/') { '/' } else { '\\' };
            for path in [
                directory.to_string(),
                format!("{directory}{separator}keep.txt"),
                format!("{directory}{separator}sub{separator}keep.txt"),
            ] {
                assert!(scope.is_excluded(&path, None), "{rule} {path}");
            }
            for path in [sibling.to_string(), format!("{sibling}{separator}keep.txt")] {
                assert!(!scope.is_excluded(&path, None), "{rule} {path}");
            }
        }
        // The first occurrence is inside a name, and only the second one ends a component.
        assert!(scope_with_exclude("*aa").is_excluded(r"C:\aaab\xaaa\file.txt", None));
    }

    fn scope_with_exclude(pattern: &str) -> IndexScope {
        build_scope(&[], &[pattern], &[])
    }

    #[test]
    fn unix_exclusions_keep_literal_backslashes() {
        let scope = build_scope(&[], &["foo"], &[]);
        assert!(!scope.is_excluded("/data/foo\\bar", None));
        let backslash_rule = scope_with_exclude(r"foo\bar");
        assert!(backslash_rule.is_excluded("/data/foo/bar/x", None));
    }

    #[test]
    fn glob_patterns_match_names_and_paths() {
        let scope = build_scope(
            &[],
            &[],
            &["*.tmp", "~$*", "Thumbs.db", r"*\build\*.o", "data?.csv", ""],
        );
        assert!(scope.is_excluded(r"C:\x\DRAFT.TMP", None));
        assert!(scope.is_excluded(r"C:\x\~$report.docx", None));
        assert!(scope.is_excluded(r"C:\x\thumbs.DB", None));
        assert!(scope.is_excluded(r"C:\proj\build\main.o", None));
        assert!(scope.is_excluded("C:/proj/BUILD/main.o", None));
        assert!(!scope.is_excluded(r"C:\proj\src\main.o", None));
        assert!(scope.is_excluded(r"C:\x\data1.csv", None));
        assert!(!scope.is_excluded(r"C:\x\data12.csv", None));
        assert!(!scope.is_excluded(r"C:\x\notes.txt", None));
        assert!(scope.is_excluded("/proj/build/main.o", None));
        let unix_glob = build_scope(&[], &[], &["*/build/*.o"]);
        assert!(unix_glob.is_excluded("/proj/Build/x.o", None));
        assert!(unix_glob.is_excluded(r"C:\proj\build\x.o", None));
        assert!(!unix_glob.is_excluded("/proj/build\\x.o", None));
    }

    #[test]
    fn non_ascii_names_match_case_insensitively() {
        let scope = build_scope(&[r"C:\Ääkköset"], &["ÖVERSIKT", "*.ΣΑΣ"], &["Ünï*.txt"]);
        assert_eq!(scope.most_specific_root(r"c:\ääkköset\a.txt"), Some(r"C:\Ääkköset"));
        assert!(scope.is_excluded(r"C:\Ääkköset\översikt\a.txt", None));
        assert!(scope.is_excluded(r"C:\x\file.σας", None));
        assert!(scope.is_excluded(r"C:\x\ÜNÏCODE.TXT", None));
        assert!(!scope.is_included(r"C:\Ääkköset\Översikt\a.txt", None));
        assert!(scope.is_included(r"C:\Ääkköset\Other\a.txt", None));
    }

    #[test]
    fn is_included_uses_the_matched_root_for_hidden_checks() {
        let scope = build_scope(&[r"C:\Users\.me\work"], &[], &[]);
        assert!(scope.is_included(r"C:\Users\.me\work\main.rs", None));
        assert!(!scope.is_included(r"C:\Users\.me\work\.git\config", None));
        assert!(!scope.is_included(r"C:\Users\.me\other\main.rs", None));
        let any_volume = IndexScope::default();
        assert!(any_volume.is_included(r"C:\data\.tmp123\a.txt", Some("C:")));
        assert!(!any_volume.is_included(r"C:\data\.cache\a.txt", Some("C:")));
    }

    #[test]
    fn public_rule_helpers_match_the_scope() {
        let exclude = strings(&["foo", "*.bak", "c:/temp*", "*cache*", r"a\a", r"\"]);
        let patterns = strings(&["*.tmp", r"*\build\*.o", "Thumbs.db"]);
        let scope = IndexScope::new(Vec::new(), exclude.clone(), patterns.clone());
        for path in [
            r"C:\x\foo\a",
            r"C:\x\foobar",
            r"C:\x\a.bak",
            r"C:\temp\b",
            r"C:\x\cachedir",
            r"C:\ba\a\a",
            r"C:\a\\b",
            r"C:\x\a.tmp",
            r"C:\p\build\m.o",
            "/data/foo/a",
            "/data/foo\\bar",
            "/p/build/m.o",
            r"C:\x\plain.txt",
        ] {
            assert_eq!(
                scope.is_excluded(path, None),
                matches_exclude_rules(path, &exclude)
                    || matches_exclude_globs(path, &patterns)
                    || has_hidden_component_within_root(path, None),
                "{path}"
            );
        }
    }
}

#[cfg(test)]
mod test_unicode_root_suffix {
    use super::*;

    #[test]
    fn hidden_detection_handles_asymmetric_utf8_case_folding_roots() {
        // 'Ⱥ' (2 bytes) lowercases to 'ⱥ' (3 bytes).
        assert!(has_hidden_component_within_root(
            r"C:\ȺȺ\.secret\file.txt",
            Some(r"C:\ⱥⱥ")
        ));
        assert!(has_hidden_component_within_root(
            r"C:\ⱥⱥ\.secret\file.txt",
            Some(r"C:\ȺȺ")
        ));
        assert!(!has_hidden_component_within_root(
            r"C:\.hidden_parent\ȺȺ\visible.txt",
            Some(r"C:\.hidden_parent\ⱥⱥ")
        ));

        // 'ẞ' (3 bytes) lowercases to 'ß' (2 bytes).
        assert!(has_hidden_component_within_root(r"C:\ßß\.hidden.txt", Some(r"C:\ẞẞ")));
        assert!(has_hidden_component_within_root(r"C:\ẞẞ\.hidden.txt", Some(r"C:\ßß")));

        // 'İ' (2 bytes) lowercases to "i\u{307}" (3 bytes).
        assert!(has_hidden_component_within_root(
            "C:\\İİ\\.hidden.txt",
            Some("C:\\i\u{307}i\u{307}")
        ));
        assert!(has_hidden_component_within_root(
            "C:\\i\u{307}i\u{307}\\.hidden.txt",
            Some("C:\\İİ")
        ));

        // Greek final sigma changes form at the end of a component ("ΟΔΟΣ" -> "οδος").
        assert!(has_hidden_component_within_root(
            r"C:\ΟΔΟΣ\.hidden.txt",
            Some(r"C:\οδος")
        ));
        assert!(has_hidden_component_within_root(
            r"C:\οδος\.hidden.txt",
            Some(r"C:\ΟΔΟΣ")
        ));
    }

    #[test]
    fn scope_inclusion_excludes_hidden_entries_under_case_length_changing_roots() {
        let scope = IndexScope::new(
            vec![r"C:\ⱥⱥ".to_string(), "C:\\i\u{307}i\u{307}".to_string()],
            Vec::new(),
            Vec::new(),
        );

        assert!(!scope.is_included(r"C:\ȺȺ\.git\config", None));
        assert!(scope.is_included(r"C:\ȺȺ\visible.txt", None));
        assert!(!scope.is_included("C:\\İİ\\.env", None));
        assert!(scope.is_included("C:\\İİ\\visible.txt", None));
    }
}

#[cfg(test)]
mod test_scope_mutation_gaps {
    use super::*;

    #[test]
    fn only_a_drive_letter_before_a_root_is_dropped() {
        assert_eq!(path_from_root(r"c:\data", '\\'), r"\data");
        assert_eq!(path_from_root("c:data", '\\'), "c:data");
        assert_eq!(path_from_root(r"ab:\data", '\\'), r"ab:\data");
        assert_eq!(path_from_root("c:/data", '/'), "c:/data");
        assert_eq!(path_from_root(r"\data", '\\'), r"\data");
    }

    #[test]
    fn subtree_entry_inclusion_checks_root_boundary_and_unc_paths() {
        let unix_scope = IndexScope::new(vec!["/media".to_string()], Vec::new(), vec!["*/secret".to_string()]);
        // `subtree_root` itself matches `*/secret`, sitting exactly at `separator_index == root_len`.
        assert!(!unix_scope.is_subtree_entry_included("/media/secret/file.txt", "/media/secret", None));
        assert!(unix_scope.is_subtree_entry_included("/media/public/file.txt", "/media/public", None));

        // UNC paths start with `/` when forward-slashed, yet must be handled as Windows-style paths.
        let unc_scope = IndexScope::new(
            vec!["//server/share".to_string()],
            vec!["blocked".to_string()],
            Vec::new(),
        );
        assert!(!unc_scope.is_subtree_entry_included("//server/share/blocked/file.txt", "//server/share", None));
    }

    #[test]
    fn path_within_root_and_specificity_cover_slash_roots_mixed_styles_and_components() {
        assert!(is_path_within_root("/data/file.txt", "/"));
        assert!(!is_path_within_root("relative/file.txt", "/"));
        assert!(!is_path_within_root("/data/file.txt", "///root_missing"));
        assert!(!is_path_within_root(r"C:\data\file.txt", "/data"));
        assert!(!is_path_within_root("/data/file.txt", r"C:\data"));

        let root_slash = PreparedRoot::new("/");
        assert!(root_slash.contains(&PathForms::new("/alpha/file.txt")));
        assert!(!root_slash.contains(&PathForms::new("relative.txt")));
        assert!(!PreparedRoot::new(r"C:\data").contains(&PathForms::new("/data/file.txt")));
        assert!(!PreparedRoot::new("/data").contains(&PathForms::new(r"C:\data\file.txt")));

        assert_eq!(root_specificity("/data/sub").components, 2);
        assert_eq!(root_specificity(r"C:\Users\Docs").components, 3);
    }

    #[test]
    fn backslash_exclude_glob_matches_unix_path_via_windows_form() {
        assert!(matches_exclude_globs(
            "/data/secret/file.txt",
            &[r"*\secret\*".to_string()]
        ));
        assert!(!matches_exclude_globs(
            "/data/public/file.txt",
            &[r"*\secret\*".to_string()]
        ));
    }

    #[test]
    fn hidden_component_checks_unrelated_root_and_forward_slash_windows_paths() {
        // When `matched_root` does not contain `path`, the entry name itself is still checked.
        assert!(has_hidden_component_within_root("/other/.secret", Some("/data")));
        assert!(!has_hidden_component_within_root("/other/visible.txt", Some("/data")));

        // Forward-slash Windows path with a hidden intermediate directory inside the root.
        assert!(has_hidden_component_within_root(
            "C:/data/.hidden/file.txt",
            Some(r"C:\data")
        ));
        assert!(has_hidden_component_within_root(
            "C:/data/sub/.hidden/file.txt",
            Some(r"C:\data")
        ));
        assert_eq!(
            relative_suffix_after_root("C:/data/sub/file.txt", r"C:\data"),
            "sub/file.txt"
        );
    }

    #[test]
    fn glob_matches_backtracks_after_mid_pattern_star_and_handles_trailing_stars() {
        let backtrack_pattern: Vec<char> = "ab*xd".chars().collect();
        assert!(glob_matches(&"abxcxd".chars().collect::<Vec<_>>(), &backtrack_pattern));
        assert!(!glob_matches(&"abxcxe".chars().collect::<Vec<_>>(), &backtrack_pattern));

        let trailing_star: Vec<char> = "foo**".chars().collect();
        assert!(glob_matches(&"foo".chars().collect::<Vec<_>>(), &trailing_star));
    }

    #[test]
    fn ancestor_directory_globs_apply_consistently_bounded_by_owning_root() {
        let scope = IndexScope::new(vec![r"C:\Media".to_string()], Vec::new(), vec!["*.tmp".to_string()]);
        assert!(!scope.is_included(r"C:\Media\cache.tmp", Some("C:")));
        assert!(
            !scope.is_included(r"C:\Media\cache.tmp\keep.txt", Some("C:")),
            "descendant of glob-excluded directory must be excluded by is_included"
        );
        assert!(!scope.is_included(r"C:\Media\cache.tmp\deep\keep.txt", Some("C:")));
        assert!(scope.is_included(r"C:\Media\keep\good.txt", Some("C:")));

        // Overlapping more-specific root inside a glob-matching ancestor stays included.
        let overlapping = IndexScope::new(
            vec![r"C:\Media".to_string(), r"C:\Media\cache.tmp\allowed".to_string()],
            Vec::new(),
            vec!["*.tmp".to_string()],
        );
        assert!(!overlapping.is_included(r"C:\Media\cache.tmp\keep.txt", Some("C:")));
        assert!(overlapping.is_included(r"C:\Media\cache.tmp\allowed\keep.txt", Some("C:")));

        // Unix paths work identically.
        let unix_scope = IndexScope::new(vec!["/data".to_string()], Vec::new(), vec!["*.tmp".to_string()]);
        assert!(!unix_scope.is_included("/data/cache.tmp/keep.txt", Some("/")));
        assert!(unix_scope.is_included("/data/good/keep.txt", Some("/")));
    }
}

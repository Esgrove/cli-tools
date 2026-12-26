//! Line length discovery from project configuration files.
//!
//! Walks up from a file's directory looking for `.editorconfig`, `rustfmt.toml`, `pyproject.toml`, `.clang-format`,
//! flake8 configuration, Prettier and markdownlint configuration,
//! and returns the first line length limit that applies to the file.
//! Results are cached per directory and file kind.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::file_kind::FileKind;
use cli_tools_common::glob_to_regex;

/// Matches a Prettier `printWidth` setting in JSON or YAML.
static RE_PRINT_WIDTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""?printWidth"?\s*[:=]\s*(\d+)"#).expect("Invalid printWidth regex"));

/// Matches a clang-format `ColumnLimit` setting.
static RE_COLUMN_LIMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*ColumnLimit:\s*(\d+)").expect("Invalid ColumnLimit regex"));

/// Matches a markdownlint `line_length` setting in JSON or YAML.
///
/// The key must start a word, so `code_block_line_length` and `heading_line_length` do not match.
static RE_LINE_LENGTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:^|[^\w])"?line_length"?\s*[:=]\s*(\d+)"#).expect("Invalid line_length regex"));

/// A discovered line width limit and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidthSource {
    /// The maximum line width.
    pub width: usize,
    /// Configuration file that defined it.
    pub file: PathBuf,
    /// Setting name inside the file.
    pub key: String,
}

/// Resolves and caches project line widths per directory and file kind.
#[derive(Debug, Default)]
pub struct WidthResolver {
    /// Cached `.editorconfig` parses and tool-specific width lookups keyed by directory.
    directories: HashMap<PathBuf, DirectoryCache>,
}

/// Cached configuration state for one directory.
#[derive(Debug)]
struct DirectoryCache {
    /// Parsed `.editorconfig` in this directory, if present.
    editorconfig: Option<ParsedEditorConfig>,
    /// Tool-specific width lookups already evaluated for this directory.
    tool_widths: Vec<(FileKind, Option<WidthSource>)>,
}

/// Parsed `.editorconfig` file with precompiled `max_line_length` section matchers.
#[derive(Debug)]
struct ParsedEditorConfig {
    /// Path to the `.editorconfig` file.
    path: PathBuf,
    /// Whether this file declares `root = true`.
    is_root: bool,
    /// Sections that define `max_line_length`, in source order.
    sections: Vec<EditorConfigSection>,
}

/// One `.editorconfig` section that specifies a `max_line_length` value.
#[derive(Debug)]
struct EditorConfigSection {
    /// Compiled glob matcher for the section header.
    matcher: SectionMatcher,
    /// Effective `max_line_length` setting declared by this section.
    setting: EditorConfigSetting,
}

/// Outcome of checking one `.editorconfig` file for a matching `max_line_length` setting.
enum EditorConfigWidth {
    /// A numeric line length was set for the file.
    Width(WidthSource),
    /// `max_line_length = off` explicitly disabled line length inheritance.
    Off,
    /// No matching `max_line_length` setting was present.
    Unset,
}

/// Effective `max_line_length` value inside one `.editorconfig` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorConfigSetting {
    /// A positive numeric line length.
    Width(usize),
    /// `max_line_length = off`.
    Off,
}

/// Precompiled matcher for an `.editorconfig` section header.
#[derive(Debug)]
enum SectionMatcher {
    /// Wildcard `[*]` matching every file name.
    Any,
    /// Plain file name suffix such as `[*.rs]`.
    Suffix(String),
    /// Plain exact file name such as `[README.md]`.
    ExactName(String),
    /// Compiled regular expression for complex or path-qualified globs.
    Glob {
        /// Compiled regular expression for the glob.
        regex: Regex,
        /// Whether to match against the slash-normalized path relative to the `.editorconfig` directory.
        match_relative_path: bool,
    },
}

impl WidthResolver {
    /// Create an empty resolver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Width for the given file, reusing cached directory configs when seen before.
    ///
    /// Parsed `.editorconfig` files and their compiled section matchers are cached per directory,
    /// so filename globs such as `[README.md]` vs `[*.md]` resolve independently without re-reading disk
    /// or recompiling regular expressions.
    pub fn resolve(&mut self, file: &Path, kind: FileKind) -> Option<WidthSource> {
        let resolved_file = resolve_against_current_dir(file);
        let start = resolved_file.parent()?;
        let mut editorconfig_off = false;
        for directory in start.ancestors() {
            if !self.directories.contains_key(directory) {
                let cache = DirectoryCache {
                    editorconfig: ParsedEditorConfig::load(directory),
                    tool_widths: Vec::new(),
                };
                self.directories.insert(directory.to_path_buf(), cache);
            }
            let Some(entry) = self.directories.get_mut(directory) else {
                continue;
            };
            let is_root = if let Some(parsed) = &entry.editorconfig {
                if !editorconfig_off {
                    match parsed.width_for(directory, &resolved_file) {
                        EditorConfigWidth::Width(source) => return Some(source),
                        EditorConfigWidth::Off => editorconfig_off = true,
                        EditorConfigWidth::Unset => {}
                    }
                }
                parsed.is_root
            } else {
                false
            };
            if let Some(specific) = entry.tool_width(directory, kind) {
                return Some(specific);
            }
            if is_root {
                break;
            }
        }
        None
    }
}

impl DirectoryCache {
    /// Return the cached tool-specific width for `kind` in `directory`, probing disk on a miss.
    fn tool_width(&mut self, directory: &Path, kind: FileKind) -> Option<WidthSource> {
        if !has_tool_config(kind) {
            return None;
        }
        if let Some((_, cached)) = self.tool_widths.iter().find(|(cached_kind, _)| *cached_kind == kind) {
            return cached.clone();
        }
        let width = tool_width_for_kind(directory, kind);
        self.tool_widths.push((kind, width.clone()));
        width
    }
}

impl ParsedEditorConfig {
    /// Read and parse `.editorconfig` in `directory`, returning `None` when absent or unreadable.
    fn load(directory: &Path) -> Option<Self> {
        let path = directory.join(".editorconfig");
        let content = fs::read_to_string(&path).ok()?;
        Some(Self::parse(path, &content))
    }

    /// Parse the contents of an `.editorconfig` file and precompile only sections with `max_line_length`.
    fn parse(path: PathBuf, content: &str) -> Self {
        let mut is_root = false;
        let mut sections = Vec::new();
        let mut current_glob: Option<&str> = None;
        let mut current_setting: Option<EditorConfigSetting> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some(section) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
                flush_editorconfig_section(current_glob, current_setting, &mut sections);
                current_glob = Some(section);
                current_setting = None;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = value.trim();
            if key.eq_ignore_ascii_case("root") && value.eq_ignore_ascii_case("true") {
                is_root = true;
            }
            if current_glob.is_some() && key.eq_ignore_ascii_case("max_line_length") {
                if value.eq_ignore_ascii_case("off") {
                    current_setting = Some(EditorConfigSetting::Off);
                } else if let Ok(parsed) = value.parse::<usize>()
                    && parsed > 0
                {
                    current_setting = Some(EditorConfigSetting::Width(parsed));
                }
            }
        }
        flush_editorconfig_section(current_glob, current_setting, &mut sections);

        Self {
            path,
            is_root,
            sections,
        }
    }

    /// Evaluate the effective `max_line_length` setting for `file` under `directory`.
    fn width_for(&self, directory: &Path, file: &Path) -> EditorConfigWidth {
        if self.sections.is_empty() {
            return EditorConfigWidth::Unset;
        }
        let file_name = file.file_name().map_or(Cow::Borrowed(""), OsStr::to_string_lossy);
        let mut relative_cache: Option<Cow<'_, str>> = None;

        // Later matching sections override earlier ones, so scanning in reverse finds the winner first.
        for section in self.sections.iter().rev() {
            let matched = match &section.matcher {
                SectionMatcher::Any => true,
                SectionMatcher::Suffix(suffix) => file_name.ends_with(suffix.as_str()),
                SectionMatcher::ExactName(exact) => file_name == exact.as_str(),
                SectionMatcher::Glob {
                    regex,
                    match_relative_path: false,
                } => regex.is_match(&file_name),
                SectionMatcher::Glob {
                    regex,
                    match_relative_path: true,
                } => {
                    let relative = relative_cache.get_or_insert_with(|| relative_posix_path(directory, file));
                    regex.is_match(relative)
                }
            };
            if matched {
                return match section.setting {
                    EditorConfigSetting::Width(width) => EditorConfigWidth::Width(WidthSource {
                        width,
                        file: self.path.clone(),
                        key: "max_line_length".to_string(),
                    }),
                    EditorConfigSetting::Off => EditorConfigWidth::Off,
                };
            }
        }
        EditorConfigWidth::Unset
    }
}

impl SectionMatcher {
    /// Compile an `.editorconfig` section glob into a reusable matcher.
    fn compile(glob: &str) -> Option<Self> {
        let glob = glob.trim();
        if glob.contains('/') {
            let trimmed = glob.strip_prefix('/').unwrap_or(glob);
            return glob_to_regex(trimmed).map(|regex| Self::Glob {
                regex,
                match_relative_path: true,
            });
        }
        if glob == "*" {
            return Some(Self::Any);
        }
        if let Some(suffix) = glob.strip_prefix('*')
            && !suffix.is_empty()
            && is_plain_glob_literal(suffix)
        {
            return Some(Self::Suffix(suffix.to_string()));
        }
        if is_plain_glob_literal(glob) {
            return Some(Self::ExactName(glob.to_string()));
        }
        glob_to_regex(glob).map(|regex| Self::Glob {
            regex,
            match_relative_path: false,
        })
    }
}

/// Walk up from the file's directory and return the first applicable line width limit.
#[must_use]
pub fn discover_width(file: &Path, kind: FileKind) -> Option<WidthSource> {
    let resolved_file = resolve_against_current_dir(file);
    let start = resolved_file.parent()?;
    let mut editorconfig_off = false;
    for directory in start.ancestors() {
        let (editorconfig, is_root) = editorconfig_width(directory, &resolved_file);
        if !editorconfig_off {
            match editorconfig {
                EditorConfigWidth::Width(source) => return Some(source),
                EditorConfigWidth::Off => editorconfig_off = true,
                EditorConfigWidth::Unset => {}
            }
        }
        let specific = tool_width_for_kind(directory, kind);
        if specific.is_some() {
            return specific;
        }
        if is_root {
            break;
        }
    }
    None
}

/// Resolve a relative file path against the current working directory.
fn resolve_against_current_dir(file: &Path) -> Cow<'_, Path> {
    if file.is_absolute() {
        Cow::Borrowed(file)
    } else if let Ok(current_dir) = std::env::current_dir() {
        Cow::Owned(current_dir.join(file))
    } else {
        Cow::Borrowed(file)
    }
}

/// Whether `kind` has any tool-specific configuration files checked alongside `.editorconfig`.
const fn has_tool_config(kind: FileKind) -> bool {
    matches!(
        kind,
        FileKind::Rust
            | FileKind::Python
            | FileKind::JavaScript
            | FileKind::Jsx
            | FileKind::Markdown
            | FileKind::CLike
            | FileKind::CSharp
            | FileKind::Dart
    )
}

/// Check tool-specific configuration files in `directory` for `kind`.
fn tool_width_for_kind(directory: &Path, kind: FileKind) -> Option<WidthSource> {
    match kind {
        FileKind::Rust => rustfmt_width(directory),
        FileKind::Python => pyproject_width(directory).or_else(|| flake8_width(directory)),
        FileKind::JavaScript | FileKind::Jsx => prettier_width(directory),
        FileKind::Markdown => markdownlint_width(directory).or_else(|| prettier_width(directory)),
        FileKind::CLike | FileKind::CSharp | FileKind::Dart => clang_format_width(directory),
        _ => None,
    }
}

/// Compile and append the completed `.editorconfig` section when it sets `max_line_length`.
fn flush_editorconfig_section(
    glob: Option<&str>,
    setting: Option<EditorConfigSetting>,
    sections: &mut Vec<EditorConfigSection>,
) {
    if let (Some(glob), Some(setting)) = (glob, setting)
        && let Some(matcher) = SectionMatcher::compile(glob)
    {
        sections.push(EditorConfigSection { matcher, setting });
    }
}

/// Return whether `text` contains no editorconfig glob metacharacters or path separators.
fn is_plain_glob_literal(text: &str) -> bool {
    !text
        .bytes()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b']' | b'{' | b'}' | b'\\' | b'/'))
}

/// Return `file` relative to `directory` with forward slashes.
fn relative_posix_path<'a>(directory: &Path, file: &'a Path) -> Cow<'a, str> {
    let Ok(relative) = file.strip_prefix(directory) else {
        return Cow::Borrowed("");
    };
    match relative.to_string_lossy() {
        Cow::Borrowed(text) if !text.contains('\\') => Cow::Borrowed(text),
        Cow::Borrowed(text) => Cow::Owned(text.replace('\\', "/")),
        Cow::Owned(text) if !text.contains('\\') => Cow::Owned(text),
        Cow::Owned(text) => Cow::Owned(text.replace('\\', "/")),
    }
}

/// Width from an `.editorconfig` in the directory, and whether that file declares itself the root.
fn editorconfig_width(directory: &Path, file: &Path) -> (EditorConfigWidth, bool) {
    let Some(parsed) = ParsedEditorConfig::load(directory) else {
        return (EditorConfigWidth::Unset, false);
    };
    let width = parsed.width_for(directory, file);
    (width, parsed.is_root)
}

/// Width from `rustfmt.toml` or `.rustfmt.toml`.
fn rustfmt_width(directory: &Path) -> Option<WidthSource> {
    ["rustfmt.toml", ".rustfmt.toml"].iter().find_map(|name| {
        let path = directory.join(name);
        let value = read_toml(&path)?;
        toml_integer(&value, &["comment_width"])
            .map(|width| (width, "comment_width"))
            .or_else(|| toml_integer(&value, &["max_width"]).map(|width| (width, "max_width")))
            .map(|(width, key)| WidthSource {
                width,
                file: path.clone(),
                key: key.to_string(),
            })
    })
}

/// Width from `pyproject.toml` ruff or black settings.
fn pyproject_width(directory: &Path) -> Option<WidthSource> {
    let path = directory.join("pyproject.toml");
    let value = read_toml(&path)?;
    let candidates: [(&[&str], &str); 3] = [
        (
            &["tool", "ruff", "lint", "pycodestyle", "max-doc-length"],
            "tool.ruff.lint.pycodestyle.max-doc-length",
        ),
        (&["tool", "ruff", "line-length"], "tool.ruff.line-length"),
        (&["tool", "black", "line-length"], "tool.black.line-length"),
    ];
    candidates.iter().find_map(|(keys, name)| {
        toml_integer(&value, keys).map(|width| WidthSource {
            width,
            file: path.clone(),
            key: (*name).to_string(),
        })
    })
}

/// Width from a `[flake8]` section in `setup.cfg`, `tox.ini`, or `.flake8`.
fn flake8_width(directory: &Path) -> Option<WidthSource> {
    ["setup.cfg", "tox.ini", ".flake8"].iter().find_map(|name| {
        let path = directory.join(name);
        let content = fs::read_to_string(&path).ok()?;
        let mut in_section = false;
        let mut doc_length = None;
        let mut line_length = None;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.starts_with('[') {
                in_section = line.eq_ignore_ascii_case("[flake8]");
                continue;
            }
            if !in_section {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let parsed = value.trim().parse::<usize>().ok().filter(|&width| width > 0);
                match key.trim() {
                    "max-doc-length" => doc_length = parsed,
                    "max-line-length" => line_length = parsed,
                    _ => {}
                }
            }
        }
        doc_length
            .map(|width| (width, "max-doc-length"))
            .or_else(|| line_length.map(|width| (width, "max-line-length")))
            .map(|(width, key)| WidthSource {
                width,
                file: path.clone(),
                key: key.to_string(),
            })
    })
}

/// Width from a Prettier configuration file.
fn prettier_width(directory: &Path) -> Option<WidthSource> {
    [
        ".prettierrc",
        ".prettierrc.json",
        ".prettierrc.yaml",
        ".prettierrc.yml",
        ".prettierrc.toml",
    ]
    .iter()
    .find_map(|name| {
        let path = directory.join(name);
        let content = fs::read_to_string(&path).ok()?;
        let uncommented = strip_comment_lines(&content);
        let width = RE_PRINT_WIDTH
            .captures(&uncommented)
            .and_then(|captures| captures.get(1))
            .and_then(|group| group.as_str().parse::<usize>().ok())
            .filter(|&width| width > 0)?;
        Some(WidthSource {
            width,
            file: path,
            key: "printWidth".to_string(),
        })
    })
}

/// Width from `.clang-format`.
///
/// `ColumnLimit: 0` means no column limit in clang-format and is ignored.
fn clang_format_width(directory: &Path) -> Option<WidthSource> {
    [".clang-format", "_clang-format"].iter().find_map(|name| {
        let path = directory.join(name);
        let content = fs::read_to_string(&path).ok()?;
        let width = RE_COLUMN_LIMIT
            .captures(&content)
            .and_then(|captures| captures.get(1))
            .and_then(|group| group.as_str().parse::<usize>().ok())
            .filter(|&width| width > 0)?;
        Some(WidthSource {
            width,
            file: path,
            key: "ColumnLimit".to_string(),
        })
    })
}

/// Width from a markdownlint configuration file.
fn markdownlint_width(directory: &Path) -> Option<WidthSource> {
    [
        ".markdownlint.json",
        ".markdownlint.jsonc",
        ".markdownlint.yaml",
        ".markdownlint.yml",
        ".markdownlint-cli2.jsonc",
        ".markdownlint-cli2.yaml",
    ]
    .iter()
    .find_map(|name| {
        let path = directory.join(name);
        let content = fs::read_to_string(&path).ok()?;
        let uncommented = strip_comment_lines(&content);
        let width = RE_LINE_LENGTH
            .captures(&uncommented)
            .and_then(|captures| captures.get(1))
            .and_then(|group| group.as_str().parse::<usize>().ok())
            .filter(|&width| width > 0)?;
        Some(WidthSource {
            width,
            file: path,
            key: "line_length".to_string(),
        })
    })
}

/// Drop comment-only lines (`//` or `#`) so commented width settings are ignored.
fn strip_comment_lines(content: &str) -> String {
    content
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//") && !trimmed.starts_with('#')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse a TOML file, returning `None` when it is missing or invalid.
fn read_toml(path: &Path) -> Option<toml::Value> {
    let content = fs::read_to_string(path).ok()?;
    toml::from_str(&content).ok()
}

/// Read a positive integer at a nested key path.
fn toml_integer(value: &toml::Value, keys: &[&str]) -> Option<usize> {
    let mut current = value;
    for key in keys {
        current = current.get(key)?;
    }
    current
        .as_integer()
        .and_then(|integer| usize::try_from(integer).ok())
        .filter(|&width| width > 0)
}

#[cfg(test)]
mod test_helpers {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    /// Create a temporary directory tree root.
    pub fn temp_root() -> TempDir {
        tempfile::tempdir().expect("failed to create temporary directory")
    }

    /// Write a file under the root, creating parent directories as needed.
    pub fn write_file(root: &Path, relative: &str, content: &str) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create parent directories");
        }
        fs::write(&path, content).expect("failed to write file");
        path
    }

    /// Path of a file under the root that does not need to exist.
    pub fn file_path(root: &Path, relative: &str) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("failed to create parent directories");
        }
        path
    }
}

#[cfg(test)]
mod test_editorconfig {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn a_line_without_a_key_value_separator_is_skipped() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "root = true\nnot a key value line\n[*]\nmax_line_length = 90\n",
        );
        let file = write_file(root.path(), "main.rs", "fn main() {}\n");
        let source = discover_width(&file, FileKind::Rust).expect("the width should be found");
        assert_eq!(source.width, 90);
    }

    #[test]
    fn a_kind_without_its_own_config_file_finds_no_width() {
        let root = temp_root();
        write_file(root.path(), ".rustfmt.toml", "max_width = 90\n");
        let file = write_file(root.path(), "build.sh", "echo hello\n");
        assert!(discover_width(&file, FileKind::Shell).is_none());
    }

    #[test]
    fn wildcard_section_applies_to_any_file() {
        let root = temp_root();
        let config = write_file(root.path(), ".editorconfig", "[*]\nmax_line_length = 100\n");
        let rust_file = file_path(root.path(), "a.rs");
        let markdown_file = file_path(root.path(), "b.md");

        let rust_result = discover_width(&rust_file, FileKind::Rust).expect("expected a width for a.rs");
        assert_eq!(rust_result.width, 100);
        assert_eq!(rust_result.file, config);
        assert_eq!(rust_result.key, "max_line_length");

        let markdown_result = discover_width(&markdown_file, FileKind::Markdown).expect("expected a width for b.md");
        assert_eq!(markdown_result.width, 100);
    }

    #[test]
    fn later_extension_section_overrides_wildcard() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "[*]\nmax_line_length = 100\n\n[*.rs]\nmax_line_length = 110\n",
        );
        let rust_file = file_path(root.path(), "a.rs");
        let markdown_file = file_path(root.path(), "b.md");

        assert_eq!(
            discover_width(&rust_file, FileKind::Rust).map(|source| source.width),
            Some(110)
        );
        assert_eq!(
            discover_width(&markdown_file, FileKind::Markdown).map(|source| source.width),
            Some(100)
        );
    }

    #[test]
    fn brace_alternation_matches_markdown_extension() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "[*.{md,markdown}]\nmax_line_length = 90\n",
        );
        let markdown_file = file_path(root.path(), "x.md");
        let rust_file = file_path(root.path(), "x.rs");

        assert_eq!(
            discover_width(&markdown_file, FileKind::Markdown).map(|source| source.width),
            Some(90)
        );
        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);
    }

    #[test]
    fn section_with_slash_matches_relative_path() {
        let root = temp_root();
        write_file(root.path(), ".editorconfig", "[src/**/*.rs]\nmax_line_length = 95\n");
        let deep_file = file_path(root.path(), "src/deep/a.rs");
        let other_file = file_path(root.path(), "other/a.rs");

        assert_eq!(
            discover_width(&deep_file, FileKind::Rust).map(|source| source.width),
            Some(95)
        );
        assert_eq!(discover_width(&other_file, FileKind::Rust), None);
    }

    #[test]
    fn max_line_length_off_yields_no_result() {
        let root = temp_root();
        write_file(root.path(), ".editorconfig", "[*]\nmax_line_length = off\n");
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);
    }

    #[test]
    fn root_true_stops_walk_but_same_directory_is_consulted() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        write_file(root.path(), "child/.editorconfig", "root = true\n");
        let rust_file = file_path(root.path(), "child/a.rs");

        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);

        let child_config = write_file(root.path(), "child/rustfmt.toml", "max_width = 90\n");
        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width from the child directory");
        assert_eq!(result.width, 90);
        assert_eq!(result.file, child_config);
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "# comment\n; another comment\n\n[*]\n\nmax_line_length = 88\n",
        );
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(
            discover_width(&rust_file, FileKind::Rust).map(|source| source.width),
            Some(88)
        );
    }
}

#[cfg(test)]
mod test_discovery_order {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn nearest_directory_wins() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        let child_config = write_file(root.path(), "child/rustfmt.toml", "max_width = 90\n");
        let rust_file = file_path(root.path(), "child/a.rs");

        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width");
        assert_eq!(result.width, 90);
        assert_eq!(result.file, child_config);
    }

    #[test]
    fn parent_config_is_found_from_nested_directory() {
        let root = temp_root();
        let config = write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        let rust_file = file_path(root.path(), "a/b/c/a.rs");

        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width");
        assert_eq!(result.width, 100);
        assert_eq!(result.file, config);
    }

    #[test]
    fn editorconfig_wins_over_tool_config_in_same_directory() {
        let root = temp_root();
        write_file(root.path(), ".editorconfig", "[*]\nmax_line_length = 100\n");
        write_file(root.path(), "rustfmt.toml", "max_width = 80\n");
        let rust_file = file_path(root.path(), "a.rs");

        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width");
        assert_eq!(result.width, 100);
        assert_eq!(result.key, "max_line_length");
    }

    #[test]
    fn no_config_files_gives_none() {
        let root = temp_root();
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);
        assert_eq!(discover_width(&rust_file, FileKind::Markdown), None);
    }
}

#[cfg(test)]
mod test_rustfmt {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn comment_width_wins_over_max_width() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 120\ncomment_width = 100\n");
        let rust_file = file_path(root.path(), "a.rs");

        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width");
        assert_eq!(result.width, 100);
        assert_eq!(result.key, "comment_width");
    }

    #[test]
    fn max_width_is_used_without_comment_width() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 120\n");
        let rust_file = file_path(root.path(), "a.rs");

        let result = discover_width(&rust_file, FileKind::Rust).expect("expected a width");
        assert_eq!(result.width, 120);
        assert_eq!(result.key, "max_width");
    }

    #[test]
    fn hidden_rustfmt_file_is_read() {
        let root = temp_root();
        write_file(root.path(), ".rustfmt.toml", "max_width = 105\n");
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(
            discover_width(&rust_file, FileKind::Rust).map(|source| source.width),
            Some(105)
        );
    }

    #[test]
    fn rustfmt_is_ignored_for_python() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 120\n");
        let python_file = file_path(root.path(), "a.py");

        assert_eq!(discover_width(&python_file, FileKind::Python), None);
    }
}

#[cfg(test)]
mod test_python {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn pyproject_prefers_ruff_doc_length_over_ruff_line_length_over_black() {
        let root = temp_root();
        write_file(
            root.path(),
            "pyproject.toml",
            "[tool.black]\nline-length = 88\n\n[tool.ruff]\nline-length = 100\n\n[tool.ruff.lint.pycodestyle]\nmax-doc-length = 90\n",
        );
        let python_file = file_path(root.path(), "a.py");

        let result = discover_width(&python_file, FileKind::Python).expect("expected a width");
        assert_eq!(result.width, 90);
        assert_eq!(result.key, "tool.ruff.lint.pycodestyle.max-doc-length");
    }

    #[test]
    fn pyproject_prefers_ruff_line_length_over_black() {
        let root = temp_root();
        write_file(
            root.path(),
            "pyproject.toml",
            "[tool.black]\nline-length = 88\n\n[tool.ruff]\nline-length = 100\n",
        );
        let python_file = file_path(root.path(), "a.py");

        let result = discover_width(&python_file, FileKind::Python).expect("expected a width");
        assert_eq!(result.width, 100);
        assert_eq!(result.key, "tool.ruff.line-length");
    }

    #[test]
    fn pyproject_falls_back_to_black() {
        let root = temp_root();
        write_file(root.path(), "pyproject.toml", "[tool.black]\nline-length = 88\n");
        let python_file = file_path(root.path(), "a.py");

        let result = discover_width(&python_file, FileKind::Python).expect("expected a width");
        assert_eq!(result.width, 88);
        assert_eq!(result.key, "tool.black.line-length");
    }

    #[test]
    fn pyproject_without_width_settings_gives_none() {
        let root = temp_root();
        write_file(root.path(), "pyproject.toml", "[project]\nname = \"example\"\n");
        let python_file = file_path(root.path(), "a.py");

        assert_eq!(discover_width(&python_file, FileKind::Python), None);
    }

    #[test]
    fn setup_cfg_flake8_max_line_length_applies_to_python() {
        let root = temp_root();
        let config = write_file(
            root.path(),
            "setup.cfg",
            "[metadata]\nname = example\n\n[flake8]\nmax-line-length = 99\n",
        );
        let python_file = file_path(root.path(), "a.py");

        let result = discover_width(&python_file, FileKind::Python).expect("expected a width");
        assert_eq!(result.width, 99);
        assert_eq!(result.file, config);
        assert_eq!(result.key, "max-line-length");
    }

    #[test]
    fn setup_cfg_flake8_ignores_the_keys_it_does_not_know() {
        let root = temp_root();
        write_file(
            root.path(),
            "setup.cfg",
            "[flake8]\nmax-complexity = 10\nselect = E,W\nmax-line-length = 99\n",
        );
        let python_file = file_path(root.path(), "a.py");

        let result = discover_width(&python_file, FileKind::Python).expect("expected a width");
        assert_eq!(result.width, 99);
    }

    #[test]
    fn setup_cfg_flake8_is_ignored_for_rust() {
        let root = temp_root();
        write_file(root.path(), "setup.cfg", "[flake8]\nmax-line-length = 99\n");
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);
    }
}

#[cfg(test)]
mod test_prettier_clang_markdownlint {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn prettierrc_applies_to_typescript_and_markdown() {
        let root = temp_root();
        let config = write_file(root.path(), ".prettierrc", "{\"printWidth\": 90}\n");
        let typescript_file = file_path(root.path(), "a.ts");
        let markdown_file = file_path(root.path(), "a.md");

        let typescript_result =
            discover_width(&typescript_file, FileKind::JavaScript).expect("expected a width for a.ts");
        assert_eq!(typescript_result.width, 90);
        assert_eq!(typescript_result.file, config);
        assert_eq!(typescript_result.key, "printWidth");

        let markdown_result = discover_width(&markdown_file, FileKind::Markdown).expect("expected a width for a.md");
        assert_eq!(markdown_result.width, 90);
    }

    #[test]
    fn prettierrc_is_ignored_for_rust() {
        let root = temp_root();
        write_file(root.path(), ".prettierrc", "{\"printWidth\": 90}\n");
        let rust_file = file_path(root.path(), "a.rs");

        assert_eq!(discover_width(&rust_file, FileKind::Rust), None);
    }

    #[test]
    fn clang_format_column_limit_applies_to_cpp() {
        let root = temp_root();
        let config = write_file(root.path(), ".clang-format", "BasedOnStyle: Google\nColumnLimit: 100\n");
        let cpp_file = file_path(root.path(), "a.cpp");

        let result = discover_width(&cpp_file, FileKind::CLike).expect("expected a width");
        assert_eq!(result.width, 100);
        assert_eq!(result.file, config);
        assert_eq!(result.key, "ColumnLimit");
    }

    #[test]
    fn markdownlint_line_length_applies_to_markdown() {
        let root = temp_root();
        let config = write_file(
            root.path(),
            ".markdownlint.json",
            "{\"MD013\": {\"line_length\": 80}}\n",
        );
        let markdown_file = file_path(root.path(), "a.md");

        let result = discover_width(&markdown_file, FileKind::Markdown).expect("expected a width");
        assert_eq!(result.width, 80);
        assert_eq!(result.file, config);
        assert_eq!(result.key, "line_length");
    }

    #[test]
    fn markdownlint_reads_line_length_rather_than_the_code_block_or_heading_length() {
        let root = temp_root();
        for content in [
            "{\"MD013\": {\"code_block_line_length\": 200, \"line_length\": 80}}\n",
            "{\"MD013\": {\"heading_line_length\": 120, \"line_length\": 80}}\n",
            "MD013:\n  code_block_line_length: 200\n  line_length: 80\n",
        ] {
            write_file(root.path(), ".markdownlint.json", content);
            let markdown_file = file_path(root.path(), "a.md");

            let result = discover_width(&markdown_file, FileKind::Markdown).expect("expected a width");

            assert_eq!(result.width, 80, "{content}");
        }
    }

    #[test]
    fn markdownlint_beats_prettier_in_same_directory() {
        let root = temp_root();
        write_file(root.path(), ".prettierrc", "{\"printWidth\": 90}\n");
        let markdownlint = write_file(
            root.path(),
            ".markdownlint.json",
            "{\"MD013\": {\"line_length\": 80}}\n",
        );
        let markdown_file = file_path(root.path(), "a.md");
        let typescript_file = file_path(root.path(), "a.ts");

        let markdown_result = discover_width(&markdown_file, FileKind::Markdown).expect("expected a width for a.md");
        assert_eq!(markdown_result.width, 80);
        assert_eq!(markdown_result.file, markdownlint);

        let typescript_result =
            discover_width(&typescript_file, FileKind::JavaScript).expect("expected a width for a.ts");
        assert_eq!(typescript_result.width, 90);
    }
}

#[cfg(test)]
mod test_width_resolver {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn returns_same_result_twice() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        let rust_file = file_path(root.path(), "a.rs");
        let mut resolver = WidthResolver::new();

        let first = resolver.resolve(&rust_file, FileKind::Rust);
        let second = resolver.resolve(&rust_file, FileKind::Rust);

        assert_eq!(first.as_ref().map(|source| source.width), Some(100));
        assert_eq!(first, second);
    }

    #[test]
    fn caches_per_directory() {
        let root = temp_root();
        let config = write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        let first_file = file_path(root.path(), "a.rs");
        let second_file = file_path(root.path(), "b.rs");
        let mut resolver = WidthResolver::new();

        let first = resolver.resolve(&first_file, FileKind::Rust);
        assert_eq!(first.as_ref().map(|source| source.width), Some(100));

        std::fs::remove_file(&config).expect("failed to remove config");
        let second = resolver.resolve(&second_file, FileKind::Rust);
        assert_eq!(first, second);
        assert_eq!(discover_width(&second_file, FileKind::Rust), None);
    }

    #[test]
    fn caches_per_file_kind() {
        let root = temp_root();
        write_file(root.path(), "rustfmt.toml", "max_width = 100\n");
        let rust_file = file_path(root.path(), "a.rs");
        let python_file = file_path(root.path(), "a.py");
        let mut resolver = WidthResolver::new();

        assert_eq!(
            resolver.resolve(&rust_file, FileKind::Rust).map(|source| source.width),
            Some(100)
        );
        assert_eq!(resolver.resolve(&python_file, FileKind::Python), None);
    }

    #[test]
    fn clang_format_column_limit_zero_is_ignored() {
        let root = temp_root();
        write_file(root.path(), ".clang-format", "ColumnLimit: 0\n");
        let cpp_file = file_path(root.path(), "main.cpp");

        assert_eq!(
            discover_width(&cpp_file, FileKind::CLike),
            None,
            "ColumnLimit: 0 means unlimited and must not be treated as width 0"
        );
    }

    #[test]
    fn editorconfig_max_line_length_off_stops_inheriting_parent_width() {
        let root = temp_root();
        write_file(root.path(), ".editorconfig", "[*.md]\nmax_line_length = 80\n");
        write_file(root.path(), "sub/.editorconfig", "[*.md]\nmax_line_length = off\n");
        let child_md = file_path(root.path(), "sub/doc.md");

        assert_eq!(
            discover_width(&child_md, FileKind::Markdown),
            None,
            "child max_line_length = off must override parent .editorconfig"
        );
    }

    #[test]
    fn width_resolver_distinguishes_sibling_files_matching_different_editorconfig_globs() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "[*.md]\nmax_line_length = 80\n\n[README.md]\nmax_line_length = 120\n",
        );
        let other_md = file_path(root.path(), "NOTES.md");
        let readme_md = file_path(root.path(), "README.md");
        let mut resolver = WidthResolver::new();

        assert_eq!(
            resolver.resolve(&other_md, FileKind::Markdown).map(|s| s.width),
            Some(80)
        );
        assert_eq!(
            resolver.resolve(&readme_md, FileKind::Markdown).map(|s| s.width),
            Some(120)
        );
    }

    #[test]
    fn width_resolver_matches_discover_width_across_nested_configs_and_globs() {
        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            concat!(
                "root = true\n",
                "[*]\n",
                "indent_style = space\n",
                "max_line_length = 100\n",
                "[*.{md,markdown}]\n",
                "max_line_length = 80\n",
                "[README.md]\n",
                "max_line_length = 120\n",
                "[src/**/*.rs]\n",
                "max_line_length = 110\n",
                "[*.sh]\n",
                "indent_size = 2\n",
            ),
        );
        write_file(
            root.path(),
            "sub/.editorconfig",
            "[*.md]\nmax_line_length = off\n[*.rs]\nmax_line_length = 0\n",
        );
        write_file(root.path(), "sub/rustfmt.toml", "max_width = 96\n");
        write_file(root.path(), "isolated/.editorconfig", "root = true\n");

        let cases = [
            (file_path(root.path(), "README.md"), FileKind::Markdown),
            (file_path(root.path(), "NOTES.md"), FileKind::Markdown),
            (file_path(root.path(), "src/nested/lib.rs"), FileKind::Rust),
            (file_path(root.path(), "bin/tool.rs"), FileKind::Rust),
            (file_path(root.path(), "run.sh"), FileKind::Shell),
            (file_path(root.path(), "sub/doc.md"), FileKind::Markdown),
            (file_path(root.path(), "sub/lib.rs"), FileKind::Rust),
            (file_path(root.path(), "isolated/main.rs"), FileKind::Rust),
        ];

        let mut resolver = WidthResolver::new();
        for (path, kind) in &cases {
            assert_eq!(
                resolver.resolve(path, *kind),
                discover_width(path, *kind),
                "mismatch for {path:?} ({kind:?})"
            );
        }
        // Second pass exercises full warm cache hits.
        for (path, kind) in &cases {
            assert_eq!(
                resolver.resolve(path, *kind),
                discover_width(path, *kind),
                "warm cache mismatch for {path:?} ({kind:?})"
            );
        }
    }
}

#[cfg(test)]
mod test_width_resolver_relative_paths {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn resolves_relative_paths_against_parent_editorconfig_without_poisoning_cache() {
        const CHILD_ENV: &str = "SLB_WIDTH_RESOLVER_SUBPROCESS_CWD";

        if std::env::var_os(CHILD_ENV).is_some() {
            let mut readme_first = WidthResolver::new();
            assert_eq!(
                readme_first
                    .resolve(Path::new("README.md"), FileKind::Markdown)
                    .map(|source| source.width),
                Some(120)
            );
            assert_eq!(
                readme_first
                    .resolve(Path::new("NOTES.md"), FileKind::Markdown)
                    .map(|source| source.width),
                Some(80)
            );

            let mut notes_first = WidthResolver::new();
            assert_eq!(
                notes_first
                    .resolve(Path::new("NOTES.md"), FileKind::Markdown)
                    .map(|source| source.width),
                Some(80)
            );
            assert_eq!(
                notes_first
                    .resolve(Path::new("README.md"), FileKind::Markdown)
                    .map(|source| source.width),
                Some(120)
            );
            return;
        }

        let root = temp_root();
        write_file(
            root.path(),
            ".editorconfig",
            "root = true\n\n[*.md]\nmax_line_length = 80\n\n[README.md]\nmax_line_length = 120\n",
        );
        let child_dir = root.path().join("sub");
        std::fs::create_dir_all(&child_dir).expect("create child directory");

        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .current_dir(&child_dir)
            .env(CHILD_ENV, "1")
            .args([
                "--exact",
                "project_config::test_width_resolver_relative_paths::resolves_relative_paths_against_parent_editorconfig_without_poisoning_cache",
                "--nocapture",
            ])
            .output()
            .expect("spawn child test");
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod test_project_config_mutation_gaps {
    use super::test_helpers::*;
    use super::*;

    #[test]
    fn zero_widths_are_ignored_across_config_formats_and_flake8_max_doc_length_wins() {
        let dir = tempfile::tempdir().unwrap();

        // EditorConfig: root = false does not set is_root; comments and max_line_length = 0 are ignored.
        write_file(
            dir.path(),
            ".editorconfig",
            "# comment\n; semicolon comment\nroot = false\n\n[*.rs]\nmax_line_length = 0\n",
        );
        let target_rs = dir.path().join("lib.rs");
        let (ec_result, is_root) = editorconfig_width(dir.path(), &target_rs);
        assert!(matches!(ec_result, EditorConfigWidth::Unset));
        assert!(!is_root);

        // Flake8: max-doc-length = 0 is ignored, positive max-doc-length takes priority over max-line-length.
        write_file(
            dir.path(),
            ".flake8",
            "[flake8]\nmax-doc-length = 0\nmax-line-length = 0\n",
        );
        assert!(flake8_width(dir.path()).is_none());
        write_file(
            dir.path(),
            ".flake8",
            "[flake8]\nmax-doc-length = 72\nmax-line-length = 100\n",
        );
        assert_eq!(flake8_width(dir.path()).map(|source| source.width), Some(72));

        // Prettier & markdownlint ignore zero values and comment lines starting with `//` or `#`.
        write_file(
            dir.path(),
            ".prettierrc",
            "// printWidth: 80\n# printWidth: 90\n{\"printWidth\": 0}\n",
        );
        assert!(prettier_width(dir.path()).is_none());

        write_file(
            dir.path(),
            ".markdownlint.jsonc",
            "// \"line_length\": 80\n# line_length: 90\n{\"line_length\": 0}\n",
        );
        assert!(markdownlint_width(dir.path()).is_none());

        // TOML integer rejects 0.
        let toml_zero: toml::Value = toml::from_str("max_width = 0\n").unwrap();
        assert_eq!(toml_integer(&toml_zero, &["max_width"]), None);
    }
}

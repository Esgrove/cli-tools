//! Path and text helpers shared by the `cli-tools` binaries.
//!
//! Holds the conversions from paths to display strings with invalid Unicode handling,
//! the helpers that shorten a path for printing by making it relative to a root,
//! the small text helpers several tools need,
//! such as reading the leading whitespace of a line and translating a glob into a regular expression,
//! and the lookup of executables on `PATH`.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use regex::Regex;
use walkdir::WalkDir;

/// Longest file name in UTF-8 bytes that APFS and ext4 accept, which also fits the 255 UTF-16 units of NTFS.
const MAXIMUM_FILE_NAME_BYTES: usize = 255;

/// Characters Windows does not allow in the name of a file or directory, besides the path separators.
const WINDOWS_FORBIDDEN_NAME_CHARACTERS: [char; 7] = ['<', '>', ':', '"', '|', '?', '*'];

/// Device names Windows reserves, which cannot name a file or directory with or without an extension.
const WINDOWS_RESERVED_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2",
    "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Case-insensitive include and exclude matcher supporting both globs and substring patterns.
///
/// Patterns containing glob metacharacters (`*`, `?`, `[`, `{`) are compiled with [`glob_to_regex`].
/// Plain patterns without metacharacters match as case-insensitive substrings anywhere in the name.
/// Multiple `include` patterns are combined with OR, and any matching `exclude` pattern rejects the name.
#[derive(Debug, Default, Clone)]
pub struct NameFilter {
    include: Vec<Regex>,
    exclude: Vec<Regex>,
}

/// Configuration for collecting entries from a directory tree with [`collect_entries`].
#[derive(Debug, Clone, Copy)]
pub struct WalkOptions {
    /// Recurse into subdirectories when `true`.
    /// Otherwise visit only immediate children.
    pub recurse: bool,
    /// Optional explicit maximum depth override when recursing.
    pub max_depth: Option<usize>,
    /// Collect directories instead of regular files when `true`.
    pub include_directories: bool,
    /// Skip hidden entries and system directories below the walk root.
    pub skip_hidden_and_system: bool,
}

impl NameFilter {
    /// Compile include and exclude patterns into a [`NameFilter`].
    ///
    /// Empty or whitespace-only patterns are ignored.
    ///
    /// # Errors
    /// Returns an error if any glob pattern has invalid syntax.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        let include = compile_filter_patterns(include)?;
        let exclude = compile_filter_patterns(exclude)?;
        Ok(Self { include, exclude })
    }

    /// Return whether neither include nor exclude patterns are configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Return whether `name` passes the include and exclude filters.
    #[must_use]
    pub fn matches_name(&self, name: &str) -> bool {
        if !self.include.is_empty() && !self.include.iter().any(|pattern| pattern.is_match(name)) {
            return false;
        }
        !self.exclude.iter().any(|pattern| pattern.is_match(name))
    }

    /// Return whether the file name component of `path` passes the include and exclude filters.
    #[must_use]
    pub fn matches_path(&self, path: &Path) -> bool {
        let name = path_to_filename_string(path);
        self.matches_name(&name)
    }
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            recurse: false,
            max_depth: None,
            include_directories: false,
            skip_hidden_and_system: true,
        }
    }
}

impl WalkOptions {
    /// Create walk options for files with the given recursion setting.
    #[must_use]
    pub const fn files(recurse: bool) -> Self {
        Self {
            recurse,
            max_depth: None,
            include_directories: false,
            skip_hidden_and_system: true,
        }
    }

    /// Create walk options for directories with the given recursion setting.
    #[must_use]
    pub const fn directories(recurse: bool) -> Self {
        Self {
            recurse,
            max_depth: None,
            include_directories: true,
            skip_hidden_and_system: true,
        }
    }
}

/// Convert `OsStr` to String with invalid Unicode handling.
pub fn os_str_to_string(name: &OsStr) -> String {
    name.to_str().map_or_else(
        || name.to_string_lossy().replace('\u{FFFD}', ""),
        std::string::ToString::to_string,
    )
}

/// Convert given path to string with invalid Unicode handling.
pub fn path_to_string(path: &Path) -> String {
    path.to_str().map_or_else(
        || path.to_string_lossy().to_string().replace('\u{FFFD}', ""),
        std::string::ToString::to_string,
    )
}

/// Convert given path to a string with forward slash separators for display.
///
/// Windows accepts forward slashes, so the result works in Git Bash, `PowerShell`, and cmd alike,
/// and paths joined from parts with different separators print consistently.
/// Other platforms return the path unchanged, since a backslash is a valid file name character there.
#[must_use]
pub fn path_to_slash_string(path: &Path) -> String {
    let text = path_to_string(path);
    if cfg!(windows) { text.replace('\\', "/") } else { text }
}

/// Convert given path to filename string with invalid Unicode handling.
#[must_use]
pub fn path_to_filename_string(path: &Path) -> String {
    os_str_to_string(path.file_name().unwrap_or_default())
}

/// Convert given path to file stem string with invalid Unicode handling.
#[must_use]
pub fn path_to_file_stem_string(path: &Path) -> String {
    os_str_to_string(path.file_stem().unwrap_or_default())
}

/// Convert given path to file extension lowercase string with invalid Unicode handling.
#[must_use]
pub fn path_to_file_extension_string(path: &Path) -> String {
    os_str_to_string(path.extension().unwrap_or_default()).to_lowercase()
}

/// Get the file extension from a string path and return it in lowercase.
#[must_use]
pub fn lowercase_extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
}

/// Get relative path and convert to string with invalid unicode handling.
#[must_use]
pub fn path_to_string_relative(path: &Path) -> String {
    path_to_string(&get_relative_path_from_current_working_directory(path))
}

/// Path relative to the given working directory for display.
///
/// Taking the directory as an argument keeps a run from asking the system for it once per file,
/// which is what [`path_to_string_relative`] does.
#[must_use]
pub fn path_to_string_relative_to(path: &Path, working_directory: Option<&Path>) -> String {
    path_to_string(
        working_directory
            .and_then(|directory| path.strip_prefix(directory).ok())
            .unwrap_or(path),
    )
}

/// Gets the relative path or filename from a full path based on a root directory.
///
/// If the full path is within the root directory, the function returns the relative path.
/// Otherwise, it returns just the filename. If the filename cannot be determined, the full path is returned.
///
/// ```rust
/// use std::path::Path;
/// use cli_tools_common::get_relative_path_or_filename;
///
/// let root = Path::new("/root/dir");
/// let full_path = root.join("subdir/file.txt");
/// let relative_path = get_relative_path_or_filename(&full_path, root);
/// assert_eq!(relative_path, "subdir/file.txt");
///
/// let outside_path = Path::new("/root/dir/another.txt");
/// let relative_or_filename = get_relative_path_or_filename(&outside_path, root);
/// assert_eq!(relative_or_filename, "another.txt");
/// ```
#[must_use]
pub fn get_relative_path_or_filename(full_path: &Path, root: &Path) -> String {
    if full_path == root {
        return os_str_to_string(full_path.file_name().unwrap_or_default());
    }
    full_path.strip_prefix(root).map_or_else(
        |_| {
            full_path.file_name().map_or_else(
                || full_path.display().to_string(),
                |name| name.to_string_lossy().to_string(),
            )
        },
        |relative_path| relative_path.display().to_string(),
    )
}

/// Convert the given path to be relative to the current working directory.
/// Returns the original path if the relative path cannot be created.
#[must_use]
pub fn get_relative_path_from_current_working_directory(path: &Path) -> PathBuf {
    env::current_dir().map_or_else(
        |_| path.to_path_buf(),
        |current_dir| path.strip_prefix(&current_dir).unwrap_or(path).to_path_buf(),
    )
}

/// Leading whitespace of a line.
#[must_use]
pub fn leading_whitespace(line: &str) -> &str {
    let trimmed = line.trim_start();
    line.get(..line.len() - trimmed.len()).unwrap_or_default()
}

/// Whether the text starts with the prefix, ignoring ASCII case.
#[must_use]
pub fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Convert a static string slice list into owned strings.
#[must_use]
pub fn strings_from(values: &[&str]) -> Vec<String> {
    values.iter().map(std::string::ToString::to_string).collect()
}

/// Remove repeated values, keeping the first occurrence of each in the original order.
#[must_use]
pub fn unique_in_order<I>(values: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut seen = std::collections::HashSet::new();
    values.into_iter().filter(|value| seen.insert(value.clone())).collect()
}

/// Return why `name` cannot be the name of one new file or directory, or `None` when it can.
///
/// Every platform refuses an empty name, "." and "..", a path separator, a NUL character,
/// and a name longer than [`MAXIMUM_FILE_NAME_BYTES`] bytes of UTF-8.
/// On Windows the rules of [`windows_file_name_problem`] apply as well.
/// The result completes a sentence that starts with the name, such as "contains a path separator".
#[must_use]
pub fn file_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is empty");
    }
    if name == "." || name == ".." {
        return Some("refers to a directory instead of naming one");
    }
    if name.contains(['/', '\\', '\0']) {
        return Some("contains a path separator");
    }
    if name.len() > MAXIMUM_FILE_NAME_BYTES {
        return Some("is longer than 255 bytes");
    }
    if cfg!(windows) {
        return windows_file_name_problem(name);
    }
    None
}

/// Return why Windows cannot use `name` as the name of one file or directory, or `None` when it can.
///
/// Windows rejects the characters `< > : " | ? *` and control characters,
/// where a colon would even write to an alternate data stream of another file.
/// It silently removes trailing spaces and dots, so the created name differs from the requested one,
/// and it reserves device names such as "NUL" and "COM1", also with an extension.
#[must_use]
pub fn windows_file_name_problem(name: &str) -> Option<&'static str> {
    if name
        .chars()
        .any(|character| character.is_control() || WINDOWS_FORBIDDEN_NAME_CHARACTERS.contains(&character))
    {
        return Some(
            r#"contains a character that Windows does not allow in names (< > : " | ? * or a control character)"#,
        );
    }
    if name.ends_with([' ', '.']) {
        return Some("ends with a space or a dot, which Windows removes");
    }
    let device_name = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if WINDOWS_RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(device_name))
    {
        return Some("is a device name that Windows reserves");
    }
    None
}

/// Return `path` relative to `root`, using filesystem identity when the textual prefixes differ.
///
/// The root itself gives an empty path, and a path outside the root gives `None`.
#[must_use]
pub fn relative_path_within(path: &Path, root: &Path) -> Option<PathBuf> {
    if crate::paths_refer_to_same_file(path, root) {
        return Some(PathBuf::new());
    }

    if let Ok(relative_path) = path.strip_prefix(root) {
        return Some(relative_path.to_path_buf());
    }

    path.ancestors()
        .find(|ancestor| crate::paths_refer_to_same_file(ancestor, root))
        .and_then(|matching_root| path.strip_prefix(matching_root).ok())
        .map(Path::to_path_buf)
}

/// Return the root that most closely contains `path` textually, preferring the deepest matching root.
#[must_use]
pub fn nearest_containing_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    roots
        .iter()
        .filter_map(|root| path.strip_prefix(root).ok().map(|relative| (root.as_path(), relative)))
        .min_by_key(|(_, relative)| relative.components().count())
        .map(|(root, _)| root)
}

/// Convert an editorconfig glob into an anchored regular expression.
#[must_use]
pub fn glob_to_regex(glob: &str) -> Option<Regex> {
    glob_to_regex_source(glob).and_then(|source| Regex::new(&source).ok())
}

/// Set up `command` to start a program that outlives this process and its terminal.
///
/// The program gets no standard streams and a process group of its own,
/// so it neither holds a pipe of the caller open nor receives the Ctrl-C of the terminal.
/// On Windows it starts without a console.
pub fn detach_process(command: &mut Command) -> &mut Command {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command
}

/// Return whether `name` resolves to an executable on `PATH`, or is an executable path itself.
#[must_use]
pub fn command_exists(name: &str) -> bool {
    find_command(name).is_some()
}

/// Locate an executable by name on `PATH`, or check it directly when the name contains a path separator.
///
/// On Windows, extensions from `PATHEXT` (defaulting to `.exe`, `.cmd`, `.bat`, and `.com`) are checked.
#[must_use]
pub fn find_command(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return find_executable_with_extensions(candidate);
    }
    find_command_in(name, &env::var_os("PATH")?)
}

/// Locate an executable by name in the directories of `path_variable`, a value in the format of `PATH`.
///
/// Use it when a child process gets its own `PATH`, so the program is found where that child would find it.
/// On Windows, extensions from `PATHEXT` are checked like in [`find_command`].
#[must_use]
pub fn find_command_in(name: &str, path_variable: &OsStr) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return find_executable_with_extensions(candidate);
    }
    for directory in env::split_paths(path_variable) {
        let full = directory.join(name);
        if let Some(found) = find_executable_with_extensions(&full) {
            return Some(found);
        }
    }
    None
}

/// Count the regular files under a directory, recursively.
///
/// Symlinks are not followed, and entries that cannot be read are not counted.
#[must_use]
pub fn count_files(directory: &Path) -> usize {
    WalkDir::new(directory)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .count()
}

/// Resolve a list of CLI input paths to canonical absolute paths, deduplicated in order.
///
/// When `paths` is empty, resolves the current working directory.
/// When `paths` is non-empty, every entry must be non-empty and exist on disk.
///
/// # Errors
/// Returns an error if any path is empty, missing, or inaccessible.
pub fn resolve_input_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Ok(vec![crate::resolve_input_path(None)?]);
    }
    let mut resolved = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for path in paths {
        let canonical = crate::resolve_required_input_path(path)?;
        if seen.insert(canonical.clone()) {
            resolved.push(canonical);
        }
    }
    Ok(resolved)
}

/// Normalize file extensions by trimming whitespace, stripping leading dots, lowercasing, and deduplicating.
#[must_use]
pub fn normalize_extensions<I, S>(extensions: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for raw in extensions {
        let normalized = raw.as_ref().trim().trim_start_matches('.').to_ascii_lowercase();
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            result.push(normalized);
        }
    }
    result
}

/// Return the platform-specific local data directory for `cli-tools`.
///
/// - macOS: `~/Library/Application Support/cli-tools`
/// - Windows: `%LOCALAPPDATA%\cli-tools`
/// - Linux: `~/.local/share/cli-tools`
///
/// # Errors
/// Returns an error if the operating system local data directory cannot be determined.
pub fn data_dir() -> Result<PathBuf> {
    let base = dirs::data_local_dir().context("Failed to determine local data directory")?;
    Ok(base.join("cli-tools"))
}

/// Return the path to a named file inside the `cli-tools` local data directory.
///
/// # Errors
/// Returns an error if the local data directory cannot be determined.
pub fn data_file_path(filename: &str) -> Result<PathBuf> {
    Ok(data_dir()?.join(filename))
}

/// Map a byte length in `original.to_lowercase()` back to the corresponding byte offset in `original`.
///
/// Unicode lowercasing can expand or shrink UTF-8 byte lengths (for example `'İ'` expands from 2 bytes to 3).
/// Walking characters in lockstep avoids slicing `original` at an invalid UTF-8 boundary or wrong offset.
#[must_use]
pub fn original_end_for_lowercase_prefix(original: &str, lowercase_prefix_len: usize) -> usize {
    let mut lower_consumed = 0usize;
    for (byte_index, character) in original.char_indices() {
        if lower_consumed >= lowercase_prefix_len {
            return byte_index;
        }
        lower_consumed += character.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    original.len()
}

/// Strip ANSI CSI escape sequences from `text`.
#[must_use]
pub fn strip_ansi_codes(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next_character in chars.by_ref() {
                if ('@'..='~').contains(&next_character) {
                    break;
                }
            }
        } else {
            cleaned.push(character);
        }
    }
    cleaned
}

/// Collect regular files or directories under `root` without following symlinks.
///
/// Walk errors are passed to `on_error` rather than silently discarded or aborting the entire scan.
pub fn collect_entries(root: &Path, options: &WalkOptions, mut on_error: impl FnMut(walkdir::Error)) -> Vec<PathBuf> {
    let mut walker = WalkDir::new(root).follow_links(false).min_depth(1);
    if !options.recurse {
        walker = walker.max_depth(1);
    } else if let Some(max_depth) = options.max_depth {
        walker = walker.max_depth(max_depth);
    }

    let mut entries = Vec::new();
    let skip_hidden = options.skip_hidden_and_system;
    for entry_result in walker
        .into_iter()
        .filter_entry(move |entry| !skip_hidden || !crate::should_skip_entry(entry))
    {
        match entry_result {
            Ok(entry) => {
                let file_type = entry.file_type();
                if options.include_directories {
                    if file_type.is_dir() {
                        entries.push(entry.into_path());
                    }
                } else if file_type.is_file() {
                    entries.push(entry.into_path());
                }
            }
            Err(error) => on_error(error),
        }
    }
    entries
}

/// The UTF-16 text with a terminating null, as the Win32 API takes strings.
#[cfg(windows)]
pub(crate) fn null_terminated(text: impl Iterator<Item = u16>) -> Vec<u16> {
    text.chain(std::iter::once(0)).collect()
}

/// Resolve an executable path, checking Windows `PATHEXT` extensions.
///
/// A path that already ends in one of the extensions is used as is.
/// Otherwise each extension is appended in `PATHEXT` order.
/// Files with other extensions or without one are not executable on Windows and are never returned.
#[cfg(windows)]
fn find_executable_with_extensions(base: &Path) -> Option<PathBuf> {
    let extensions = windows_executable_extensions();
    let has_executable_extension = base.extension().is_some_and(|extension| {
        let extension = format!(".{}", extension.to_string_lossy().to_ascii_lowercase());
        extensions.contains(&extension)
    });
    if has_executable_extension && is_regular_file(base) {
        return Some(base.to_path_buf());
    }
    let base_os = base.as_os_str();
    extensions.iter().find_map(|extension| {
        let mut with_extension = base_os.to_os_string();
        with_extension.push(extension);
        let candidate = PathBuf::from(with_extension);
        is_regular_file(&candidate).then_some(candidate)
    })
}

/// The lowercase executable extensions from `PATHEXT`, each with a leading dot.
///
/// Falls back to `.com`, `.exe`, `.bat`, and `.cmd` when `PATHEXT` is unset or empty.
#[cfg(windows)]
fn windows_executable_extensions() -> Vec<String> {
    parse_path_extensions(env::var("PATHEXT").ok().as_deref())
}

/// Parse a `PATHEXT` style list into lowercase extensions with a leading dot.
///
/// Falls back to `.com`, `.exe`, `.bat`, and `.cmd` when the value is missing or holds no extensions.
#[cfg(any(windows, test))]
fn parse_path_extensions(raw: Option<&str>) -> Vec<String> {
    let parsed: Vec<String> = raw
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(|extension| {
            let lower = extension.to_ascii_lowercase();
            if lower.starts_with('.') {
                lower
            } else {
                format!(".{lower}")
            }
        })
        .collect();
    if parsed.is_empty() {
        [".com", ".exe", ".bat", ".cmd"].into_iter().map(String::from).collect()
    } else {
        parsed
    }
}

/// Resolve an executable path on non-Windows platforms.
#[cfg(not(windows))]
fn find_executable_with_extensions(base: &Path) -> Option<PathBuf> {
    is_executable_file(base).then(|| base.to_path_buf())
}

/// Compile case-insensitive include or exclude patterns into regular expressions.
fn compile_filter_patterns(patterns: &[String]) -> Result<Vec<Regex>> {
    let mut compiled = Vec::with_capacity(patterns.len());
    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let has_glob_meta = trimmed.contains(['*', '?', '[', '{']);
        let regex = if has_glob_meta {
            let Some(regex) =
                glob_to_regex_source(trimmed).and_then(|source| Regex::new(&format!("(?i){source}")).ok())
            else {
                bail!("Invalid glob pattern: '{trimmed}'");
            };
            regex
        } else {
            let regex_source = format!("(?i){}", regex::escape(trimmed));
            Regex::new(&regex_source).with_context(|| format!("Invalid filter pattern: '{trimmed}'"))?
        };
        compiled.push(regex);
    }
    Ok(compiled)
}

/// Translate an editorconfig glob into the source of an anchored regular expression.
///
/// Returns `None` when the glob has an unbalanced brace or character class, or a trailing escape.
fn glob_to_regex_source(glob: &str) -> Option<String> {
    let mut pattern = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut index = 0;
    let mut brace_depth: usize = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut class_negated = false;

    while let Some(&character) = chars.get(index) {
        if in_class {
            let at_class_open = index == class_start;
            let at_negated_first = class_negated && index == class_start + 1;
            if at_class_open && (character == '!' || character == '^') {
                class_negated = true;
                pattern.push_str("^/");
            } else if character == ']' && !at_class_open && !at_negated_first {
                in_class = false;
                class_negated = false;
                pattern.push(']');
            } else if character == '\\' {
                let escaped = *chars.get(index + 1)?;
                pattern.push_str(&regex::escape(&escaped.to_string()));
                index += 2;
                continue;
            } else if matches!(character, '[' | ']' | '^' | '&' | '~')
                || (character == '-' && (at_negated_first || chars.get(index + 1) == Some(&'-')))
            {
                pattern.push('\\');
                pattern.push(character);
            } else {
                pattern.push(character);
            }
            index += 1;
            continue;
        }

        match character {
            '\\' => {
                let escaped = *chars.get(index + 1)?;
                pattern.push_str(&regex::escape(&escaped.to_string()));
                index += 2;
                continue;
            }
            '*' if chars.get(index + 1) == Some(&'*') => {
                if chars.get(index + 2) == Some(&'/') {
                    pattern.push_str("(?:(?s:.*)/)?");
                    index += 3;
                } else {
                    pattern.push_str("(?s:.*)");
                    index += 2;
                }
                continue;
            }
            '*' => pattern.push_str("[^/]*"),
            '?' => pattern.push_str("[^/]"),
            '{' => {
                brace_depth += 1;
                pattern.push_str("(?:");
            }
            '}' => {
                if brace_depth == 0 {
                    return None;
                }
                brace_depth -= 1;
                pattern.push(')');
            }
            ',' if brace_depth > 0 => pattern.push('|'),
            '[' => {
                in_class = true;
                class_start = index + 1;
                class_negated = false;
                pattern.push('[');
            }
            _ => pattern.push_str(&regex::escape(&character.to_string())),
        }
        index += 1;
    }

    if in_class || brace_depth > 0 {
        return None;
    }
    pattern.push('$');
    Some(pattern)
}

/// Whether the path is a regular file with an executable permission bit.
#[cfg(not(windows))]
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Whether the path is a regular file.
///
/// Windows has no executable permission bit, so the extension decides instead.
#[cfg(windows)]
fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(test)]
mod test_unification_helpers {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn name_filter_supports_globs_substrings_and_or_includes() {
        let filter = NameFilter::new(
            &["*.mp4".to_string(), "clip".to_string()],
            &["*sample*".to_string(), "draft".to_string()],
        )
        .unwrap();

        assert!(filter.matches_name("Movie.MP4"));
        assert!(filter.matches_name("My.Clip.mkv"));
        assert!(!filter.matches_name("Other.mkv"));
        assert!(!filter.matches_name("Movie.Sample.mp4"));
        assert!(!filter.matches_name("Clip.Draft.mkv"));
        assert!(filter.matches_path(Path::new("/Users/draft/videos/Movie.mp4")));
    }

    #[test]
    fn name_filter_rejects_invalid_glob() {
        assert!(NameFilter::new(&["[unclosed".to_string()], &[]).is_err());
    }

    #[test]
    fn normalize_extensions_strips_dots_lowercases_and_deduplicates() {
        let normalized = normalize_extensions([" .MP4 ", "mkv", ".mp4", "", "  ", ".MKV"]);
        assert_eq!(normalized, vec!["mp4", "mkv"]);
    }

    #[test]
    fn original_end_for_lowercase_prefix_handles_expanding_unicode() {
        let original = "İstanbul.Video";
        let lower_prefix_len = "i\u{307}st".len();
        let end = original_end_for_lowercase_prefix(original, lower_prefix_len);
        assert_eq!(original.get(..end), Some("İst"));
    }

    #[test]
    fn strip_ansi_codes_removes_color_sequences() {
        let colored = "\x1b[32mgreen\x1b[0m plain \x1b[1;31mred\x1b[0m";
        assert_eq!(strip_ansi_codes(colored), "green plain red");
    }

    #[test]
    fn resolve_input_paths_deduplicates_preserving_order() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();

        let resolved = resolve_input_paths(&[b.clone(), a.clone(), b]).unwrap();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0], dunce::canonicalize(dir.path().join("b")).unwrap());
        assert_eq!(resolved[1], dunce::canonicalize(&a).unwrap());
    }

    #[test]
    fn collect_entries_skips_hidden_and_symlinks() {
        let dir = TempDir::new().unwrap();
        let visible = dir.path().join("movie.mp4");
        let hidden = dir.path().join(".secret.mp4");
        let nested_dir = dir.path().join("sub");
        let nested_file = nested_dir.join("deep.mp4");
        std::fs::write(&visible, b"a").unwrap();
        std::fs::write(&hidden, b"b").unwrap();
        std::fs::create_dir(&nested_dir).unwrap();
        std::fs::write(&nested_file, b"c").unwrap();
        // The symlink is only an extra entry to skip, so the rest still runs without the privilege.
        crate::test_support::create_symlink(&visible, &dir.path().join("link.mp4"));

        let shallow = collect_entries(dir.path(), &WalkOptions::files(false), |_| {});
        assert_eq!(shallow, vec![visible.clone()]);

        let mut deep = collect_entries(dir.path(), &WalkOptions::files(true), |_| {});
        deep.sort();
        let mut expected = vec![visible, nested_file];
        expected.sort();
        assert_eq!(deep, expected);
    }
}

#[cfg(test)]
mod test_name_filter_compilation {
    use super::*;

    fn patterns(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn glob_and_substring_match_case_insensitively() {
        let filter = NameFilter::new(&patterns(&["*.MKV", "Trailer"]), &[]).unwrap();

        assert!(filter.matches_name("movie.mkv"));
        assert!(filter.matches_name("MOVIE.MKV"));
        assert!(filter.matches_name("the.TRAILER.mp4"));
        assert!(!filter.matches_name("movie.mp4"));
    }

    #[test]
    fn glob_is_anchored_but_substring_is_not() {
        let filter = NameFilter::new(&patterns(&["a*.txt"]), &patterns(&["tmp"])).unwrap();

        assert!(filter.matches_name("Alpha.TXT"));
        assert!(!filter.matches_name("beta.txt"));
        assert!(!filter.matches_name("alpha.txt.bak"));
        assert!(!filter.matches_name("aTMPb.txt"));
    }

    #[test]
    fn brace_and_class_globs_match() {
        let filter = NameFilter::new(&patterns(&["*.{mp4,mkv}", "[ab]?.txt"]), &[]).unwrap();

        assert!(filter.matches_name("Clip.MP4"));
        assert!(filter.matches_name("clip.mkv"));
        assert!(filter.matches_name("A1.txt"));
        assert!(filter.matches_name("b2.TXT"));
        assert!(!filter.matches_name("c1.txt"));
        assert!(!filter.matches_name("clip.avi"));
    }

    #[test]
    fn substring_with_regex_characters_is_literal() {
        let filter = NameFilter::new(&patterns(&["a.b(1)"]), &[]).unwrap();

        assert!(filter.matches_name("xA.B(1)y"));
        assert!(!filter.matches_name("axb(1)"));
    }

    #[test]
    fn invalid_glob_reports_pattern() {
        let error = NameFilter::new(&patterns(&["*foo}.txt", "[x"]), &[]).unwrap_err();
        assert_eq!(error.to_string(), "Invalid glob pattern: '*foo}.txt'");

        let unbalanced = NameFilter::new(&patterns(&["foo}.txt"]), &[]).unwrap();
        assert!(
            unbalanced.matches_name("A.FOO}.TXT"),
            "a closing brace alone is a substring pattern"
        );

        let exclude_error = NameFilter::new(&[], &patterns(&["  {a,b  "])).unwrap_err();
        assert_eq!(exclude_error.to_string(), "Invalid glob pattern: '{a,b'");
    }

    #[test]
    fn empty_and_whitespace_patterns_are_skipped() {
        let filter = NameFilter::new(&patterns(&["", "   "]), &patterns(&["\t"])).unwrap();

        assert!(filter.is_empty());
        assert!(filter.matches_name("anything"));
    }

    #[test]
    fn patterns_are_trimmed() {
        let filter = NameFilter::new(&patterns(&["  *.rs  "]), &patterns(&[" test "])).unwrap();

        assert!(filter.matches_name("main.rs"));
        assert!(!filter.matches_name("main_test.rs"));
    }
}

#[cfg(test)]
mod test_glob_escapes_and_boundaries {
    use super::*;

    #[test]
    fn backslash_escapes_glob_metacharacters() {
        let regex = glob_to_regex(r"file\*name\?.txt").expect("valid glob");
        assert!(regex.is_match("file*name?.txt"));
        assert!(!regex.is_match("fileXnameY.txt"));
    }

    #[test]
    fn negated_character_class_does_not_cross_directory_separator() {
        let regex = glob_to_regex("[!a]*.txt").expect("valid glob");
        assert!(regex.is_match("b.txt"));
        assert!(!regex.is_match("/b.txt"));
    }

    #[test]
    fn character_class_escapes_regex_set_operators() {
        let regex = glob_to_regex("[a&&b].txt").expect("valid glob");
        assert!(regex.is_match("&.txt"));
        assert!(regex.is_match("a.txt"));
    }

    #[test]
    fn unmatched_closing_brace_is_rejected() {
        assert!(glob_to_regex("foo}.txt").is_none());
    }

    #[test]
    fn negated_character_class_with_leading_hyphen_treats_hyphen_as_literal() {
        let hyphen_zero = glob_to_regex("[!-0]").expect("[!-0] should compile");
        assert!(!hyphen_zero.is_match("-"));
        assert!(!hyphen_zero.is_match("0"));
        assert!(!hyphen_zero.is_match("/"));
        assert!(hyphen_zero.is_match("."));
        assert!(hyphen_zero.is_match("a"));

        let hyphen_z = glob_to_regex("[!-z]").expect("[!-z] should compile");
        assert!(!hyphen_z.is_match("-"));
        assert!(!hyphen_z.is_match("z"));
        assert!(!hyphen_z.is_match("/"));
        assert!(hyphen_z.is_match("a"));
        assert!(hyphen_z.is_match("0"));

        let hyphen_dot = glob_to_regex("[!-.]").expect("[!-.] should compile");
        assert!(!hyphen_dot.is_match("-"));
        assert!(!hyphen_dot.is_match("."));
        assert!(!hyphen_dot.is_match("/"));
        assert!(hyphen_dot.is_match("a"));

        let caret_hyphen_dot = glob_to_regex("[^-.]").expect("[^-.] should compile");
        assert!(!caret_hyphen_dot.is_match("-"));
        assert!(!caret_hyphen_dot.is_match("."));
        assert!(!caret_hyphen_dot.is_match("/"));
        assert!(caret_hyphen_dot.is_match("a"));
    }
}

#[cfg(test)]
mod test_path_strings {
    use super::*;

    #[test]
    fn path_to_string_basic() {
        let path = Path::new("test/path/file.txt");
        assert_eq!(path_to_string(path), "test/path/file.txt");
    }

    #[test]
    fn path_to_slash_string_keeps_forward_slashes() {
        let path = Path::new("target/xtask-logs").join("run").join("task.log");
        assert_eq!(path_to_slash_string(&path), "target/xtask-logs/run/task.log");
    }

    #[cfg(windows)]
    #[test]
    fn path_to_slash_string_replaces_backslashes_on_windows() {
        let path = Path::new(r"C:\Users\name\project\xtask.toml");
        assert_eq!(path_to_slash_string(path), "C:/Users/name/project/xtask.toml");
    }

    #[cfg(not(windows))]
    #[test]
    fn path_to_slash_string_keeps_backslashes_in_unix_file_names() {
        let path = Path::new(r"dir/name\with\backslashes");
        assert_eq!(path_to_slash_string(path), r"dir/name\with\backslashes");
    }

    #[test]
    fn path_to_filename_string_basic() {
        let path = Path::new("test/path/file.txt");
        assert_eq!(path_to_filename_string(path), "file.txt");
    }

    #[test]
    fn path_to_file_stem_string_basic() {
        let path = Path::new("test/path/file.txt");
        assert_eq!(path_to_file_stem_string(path), "file");
    }

    #[test]
    fn path_to_file_extension_string_basic() {
        let path = Path::new("test/path/file.TXT");
        assert_eq!(path_to_file_extension_string(path), "txt");
    }

    #[test]
    fn path_to_file_extension_string_no_extension() {
        let path = Path::new("README");
        assert_eq!(path_to_file_extension_string(path), "");
    }

    #[test]
    fn lowercase_extension_basic() {
        assert_eq!(lowercase_extension("test/path/file.TXT"), Some("txt".to_string()));
    }

    #[test]
    fn lowercase_extension_no_extension() {
        assert_eq!(lowercase_extension("README"), None);
    }

    #[test]
    fn os_str_to_string_basic() {
        let os_str = OsStr::new("test.txt");
        assert_eq!(os_str_to_string(os_str), "test.txt");
    }
}

#[cfg(test)]
mod test_relative_paths {
    use super::*;

    #[test]
    fn get_relative_path_or_filename_within_root() {
        let root = Path::new("/root/dir");
        let full_path = root.join("subdir/file.txt");
        let result = get_relative_path_or_filename(&full_path, root);
        assert_eq!(result, "subdir/file.txt");
    }

    #[test]
    fn get_relative_path_or_filename_same_as_root() {
        let root = Path::new("/root/dir");
        let result = get_relative_path_or_filename(root, root);
        assert_eq!(result, "dir");
    }

    #[test]
    fn get_relative_path_or_filename_outside_root() {
        let root = Path::new("/some/root");
        let path = Path::new("/different/path/file.txt");
        let result = get_relative_path_or_filename(path, root);
        assert_eq!(result, "file.txt");
    }

    #[test]
    fn get_relative_path_or_filename_no_filename() {
        let root = Path::new("/some/root");
        let path = Path::new("/");
        let result = get_relative_path_or_filename(path, root);
        // Should return the full path display when no filename
        assert_ne!(result, "");
    }

    #[test]
    fn get_relative_path_from_cwd_returns_path() {
        let path = Path::new("some/relative/path.txt");
        let result = get_relative_path_from_current_working_directory(path);
        // Should return the same path since it's already relative
        assert_eq!(result, path);
    }

    #[test]
    fn path_to_string_relative_converts() {
        let path = Path::new("test/file.txt");
        let result = path_to_string_relative(path);
        assert!(result.contains("file.txt"));
    }

    #[test]
    fn relative_path_strips_current_working_directory() -> anyhow::Result<()> {
        let current_directory = env::current_dir()?;
        let absolute_path = current_directory.join("nested").join("file.txt");

        assert_eq!(
            get_relative_path_from_current_working_directory(&absolute_path),
            PathBuf::from("nested").join("file.txt")
        );
        Ok(())
    }

    #[test]
    fn a_path_in_the_given_working_directory_is_shown_relative() {
        let directory = Path::new("/root/dir");
        let path = directory.join("src").join("lib.rs");
        assert_eq!(
            path_to_string_relative_to(&path, Some(directory)),
            format!("src{}lib.rs", std::path::MAIN_SEPARATOR)
        );
    }

    #[test]
    fn a_path_outside_the_given_working_directory_is_shown_as_it_is() {
        let path = Path::new("/elsewhere/outside.rs");
        assert_eq!(
            path_to_string_relative_to(path, Some(Path::new("/root/dir"))),
            path_to_string(path)
        );
    }

    #[test]
    fn without_a_working_directory_the_path_is_shown_as_it_is() {
        let path = Path::new("/root/dir/src/lib.rs");
        assert_eq!(path_to_string_relative_to(path, None), path_to_string(path));
    }
}

#[cfg(test)]
mod test_text_helpers {
    use super::*;

    #[test]
    fn leading_whitespace_keeps_tabs_and_spaces() {
        assert_eq!(leading_whitespace("    text"), "    ");
        assert_eq!(leading_whitespace("\t\ttext"), "\t\t");
        assert_eq!(leading_whitespace("text"), "");
        assert_eq!(leading_whitespace("   "), "   ");
        assert_eq!(leading_whitespace(""), "");
    }

    #[test]
    fn starts_with_ignore_case_ignores_ascii_case_only() {
        assert!(starts_with_ignore_case("NOQA: E501", "noqa"));
        assert!(starts_with_ignore_case("noqa", "NOQA"));
        assert!(!starts_with_ignore_case("no", "noqa"));
        assert!(!starts_with_ignore_case("nope", "noqa"));
        assert!(starts_with_ignore_case("anything", ""));
    }

    #[test]
    fn strings_from_owns_every_value_in_order() {
        assert_eq!(strings_from(&["rs", "md"]), vec!["rs".to_string(), "md".to_string()]);
        assert_eq!(strings_from(&[]), [] as [String; 0]);
    }
}

#[cfg(test)]
mod test_glob_to_regex {
    use super::*;

    #[test]
    fn single_star_does_not_cross_directories() {
        let regex = glob_to_regex("*.rs").expect("glob should convert");
        assert!(regex.is_match("a.rs"));
        assert!(!regex.is_match("a/b.rs"));
        assert!(!regex.is_match("a.rst"));
    }

    #[test]
    fn double_star_crosses_directories() {
        let regex = glob_to_regex("**/*.rs").expect("glob should convert");
        assert!(regex.is_match("a/b.rs"));
        assert!(regex.is_match("a/b/c.rs"));
        assert!(regex.is_match("a.rs"));
    }

    #[test]
    fn a_double_star_inside_a_name_matches_anything() {
        let regex = glob_to_regex("a**b.rs").expect("glob should convert");
        assert!(regex.is_match("ab.rs"));
        assert!(regex.is_match("a-middle-b.rs"));
        assert!(!regex.is_match("a.rs"));
    }

    #[test]
    fn a_character_class_is_kept_as_it_is() {
        let regex = glob_to_regex("[abc].rs").expect("glob should convert");
        assert!(regex.is_match("a.rs"));
        assert!(regex.is_match("c.rs"));
        assert!(!regex.is_match("d.rs"));
    }

    #[test]
    fn question_mark_matches_single_character() {
        let regex = glob_to_regex("?.md").expect("glob should convert");
        assert!(regex.is_match("a.md"));
        assert!(!regex.is_match("ab.md"));
        assert!(!regex.is_match(".md"));
    }

    #[test]
    fn brace_alternation_matches_both_extensions() {
        let regex = glob_to_regex("*.{md,markdown}").expect("glob should convert");
        assert!(regex.is_match("a.md"));
        assert!(regex.is_match("a.markdown"));
        assert!(!regex.is_match("a.mdx"));
    }

    #[test]
    fn literal_characters_are_escaped() {
        let regex = glob_to_regex("a.b").expect("glob should convert");
        assert!(regex.is_match("a.b"));
        assert!(!regex.is_match("axb"));
    }

    #[test]
    fn character_ranges_negation_and_class_literals_work() {
        let range = glob_to_regex("[a-z].rs").expect("range glob");
        assert!(range.is_match("m.rs"));
        assert!(!range.is_match("M.rs"));
        assert!(!range.is_match("-.rs"));

        let negated_bang = glob_to_regex("[!abc].rs").expect("negated ! glob");
        assert!(negated_bang.is_match("d.rs"));
        assert!(!negated_bang.is_match("a.rs"));

        let negated_caret = glob_to_regex("[^abc].rs").expect("negated ^ glob");
        assert!(negated_caret.is_match("d.rs"));
        assert!(!negated_caret.is_match("b.rs"));

        let class_literals = glob_to_regex("[*?,{].txt").expect("literal glob chars inside class");
        assert!(class_literals.is_match("*.txt"));
        assert!(class_literals.is_match(",.txt"));
        assert!(!class_literals.is_match("a.txt"));
    }

    #[test]
    fn nested_braces_match_all_alternatives() {
        let regex = glob_to_regex("*.{rs,{md,txt}}").expect("nested brace glob");
        assert!(regex.is_match("main.rs"));
        assert!(regex.is_match("notes.md"));
        assert!(regex.is_match("readme.txt"));
        assert!(!regex.is_match("image.png"));
    }
}

#[cfg(test)]
mod test_detach_process {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_child_leads_its_own_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("group");
        let mut command = Command::new("sh");
        command.args(["-c", "ps -o pgid= -p $$ > \"$1\"", "sh"]).arg(&output);

        let mut child = detach_process(&mut command).spawn().unwrap();
        assert!(child.wait().unwrap().success());

        let group = std::fs::read_to_string(output).unwrap();
        assert_eq!(group.trim(), child.id().to_string());
    }

    #[cfg(windows)]
    #[test]
    fn the_child_runs_without_a_console() {
        // "con" opens the console of the process, which a detached process does not have.
        let mut command = Command::new("cmd");
        command.args(["/d", "/c", "type nul > con && exit 1 || exit 7"]);
        assert_eq!(detach_process(&mut command).status().unwrap().code(), Some(7));
    }
}

#[cfg(test)]
mod test_find_command {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn finds_shell_on_path() {
        assert!(command_exists("sh"));
        assert!(find_command("sh").is_some_and(|path| path.is_absolute()));
    }

    #[test]
    fn rejects_missing_command_and_directories() {
        assert!(!command_exists("cli-tools-definitely-missing-command"));
        let directory = env::temp_dir();
        assert!(find_command(&directory.to_string_lossy()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn checks_direct_paths_for_the_executable_bit() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let script = temp.path().join("tool");
        std::fs::write(&script, "#!/bin/sh\n").expect("should write");
        assert!(find_command(&script.to_string_lossy()).is_none());
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("should chmod");
        assert_eq!(find_command(&script.to_string_lossy()), Some(script));
    }

    #[cfg(windows)]
    #[test]
    fn finds_command_interpreter_on_path() {
        assert!(command_exists("cmd"));
        assert!(command_exists("cmd.exe"));
        assert!(find_command("cmd").is_some_and(|path| path.is_absolute()));
    }

    #[cfg(windows)]
    #[test]
    fn appends_path_extensions_to_direct_paths() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let script = temp.path().join("tool.cmd");
        std::fs::write(&script, "@echo off\r\n").expect("should write");
        let base = temp.path().join("tool");
        assert_eq!(find_command(&base.to_string_lossy()), Some(script.clone()));
        assert_eq!(find_command(&script.to_string_lossy()), Some(script));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_files_without_an_executable_extension() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let extensionless = temp.path().join("tool");
        std::fs::write(&extensionless, "#!/bin/sh\n").expect("should write");
        assert!(find_command(&extensionless.to_string_lossy()).is_none());

        let text = temp.path().join("notes.txt");
        std::fs::write(&text, "text").expect("should write");
        assert!(find_command(&text.to_string_lossy()).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn matches_executable_extensions_case_insensitively() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let script = temp.path().join("TOOL.BAT");
        std::fs::write(&script, "@echo off\r\n").expect("should write");
        assert_eq!(find_command(&script.to_string_lossy()), Some(script));
    }

    #[test]
    fn parses_path_extensions_with_defaults() {
        assert_eq!(parse_path_extensions(None), [".com", ".exe", ".bat", ".cmd"]);
        assert_eq!(parse_path_extensions(Some(" ; ;")), [".com", ".exe", ".bat", ".cmd"]);
        assert_eq!(
            parse_path_extensions(Some(".EXE;.Cmd; ps1 ;")),
            [".exe", ".cmd", ".ps1"]
        );
    }
}

#[cfg(test)]
mod test_count_files {
    use super::*;

    /// Create an empty file, creating its parent directories.
    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("path should have a parent")).expect("should create parents");
        std::fs::write(path, "").expect("should write file");
    }

    #[test]
    fn counts_files_in_nested_directories() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        touch(&temp.path().join("a.txt"));
        touch(&temp.path().join("nested/b.txt"));
        touch(&temp.path().join("nested/deeper/c.txt"));
        std::fs::create_dir(temp.path().join("empty")).expect("should create directory");

        assert_eq!(count_files(temp.path()), 3);
    }

    #[test]
    fn missing_directory_has_no_files() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        assert_eq!(count_files(&temp.path().join("missing")), 0);
    }

    #[test]
    fn symlinks_are_not_counted() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        touch(&temp.path().join("outside/target.txt"));
        touch(&temp.path().join("inside/real.txt"));
        if !crate::test_support::create_symlink(&temp.path().join("outside"), &temp.path().join("inside/linked")) {
            return;
        }

        assert_eq!(count_files(&temp.path().join("inside")), 1);
    }
}

#[cfg(test)]
mod test_unique_in_order {
    use super::*;

    #[test]
    fn keeps_the_first_occurrence_in_order() {
        let values = ["b", "a", "b", "c", "a"].map(String::from);
        assert_eq!(unique_in_order(values), ["b", "a", "c"]);
    }

    #[test]
    fn compares_values_exactly() {
        let values = ["Name", "name", "name "].map(String::from);
        assert_eq!(unique_in_order(values), ["Name", "name", "name "]);
    }

    #[test]
    fn empty_input_gives_empty_output() {
        assert_eq!(unique_in_order(Vec::new()), Vec::<String>::new());
    }
}

#[cfg(test)]
mod test_root_relative_paths {
    use super::*;

    #[test]
    fn relative_path_within_strips_the_root() {
        let path = Path::new("/media/root/shows/file.mp4");
        assert_eq!(
            relative_path_within(path, Path::new("/media/root")),
            Some(PathBuf::from("shows/file.mp4"))
        );
    }

    #[test]
    fn relative_path_within_gives_none_outside_the_root() {
        assert_eq!(
            relative_path_within(Path::new("/other/file.mp4"), Path::new("/media/root")),
            None
        );
    }

    #[test]
    fn relative_path_within_follows_a_symlinked_root() {
        let temp = tempfile::tempdir().expect("should create temp dir");
        let real_root = temp.path().join("real");
        std::fs::create_dir_all(real_root.join("nested")).expect("should create directories");
        let canonical_root = real_root.canonicalize().expect("should canonicalize");

        assert_eq!(
            relative_path_within(&canonical_root.join("nested"), &real_root),
            Some(PathBuf::from("nested"))
        );
        assert_eq!(relative_path_within(&real_root, &real_root), Some(PathBuf::new()));
    }

    #[test]
    fn nearest_containing_root_prefers_the_deepest_root() {
        let roots = [PathBuf::from("/media"), PathBuf::from("/media/shows")];
        assert_eq!(
            nearest_containing_root(Path::new("/media/shows/a/file.mp4"), &roots),
            Some(Path::new("/media/shows"))
        );
        assert_eq!(
            nearest_containing_root(Path::new("/media/movies/file.mp4"), &roots),
            Some(Path::new("/media"))
        );
        assert_eq!(nearest_containing_root(Path::new("/other/file.mp4"), &roots), None);
    }
}

#[cfg(test)]
mod test_utils_edge_cases {
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use tempfile::TempDir;

    #[test]
    fn name_filter_is_empty_and_matches_path_check_both_lists() {
        let empty = NameFilter::new(&[], &[]).unwrap();
        assert!(empty.is_empty());

        let include_only = NameFilter::new(&["*.mp4".to_string()], &[]).unwrap();
        assert!(!include_only.is_empty());
        assert!(include_only.matches_path(Path::new("/videos/clip.mp4")));
        assert!(!include_only.matches_path(Path::new("/videos/clip.mkv")));

        let exclude_only = NameFilter::new(&[], &["*.tmp".to_string()]).unwrap();
        assert!(!exclude_only.is_empty());
        assert!(exclude_only.matches_path(Path::new("/videos/clip.mp4")));
        assert!(!exclude_only.matches_path(Path::new("/videos/clip.tmp")));
    }

    #[test]
    fn find_command_handles_explicit_paths_and_empty_names() {
        assert_eq!(find_command(""), None);
        assert_eq!(find_command_in("", OsStr::new("")), None);

        let dir = TempDir::new().unwrap();
        let tool = dir.path().join(format!("mytool{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let explicit = tool.to_string_lossy().into_owned();
        assert_eq!(find_command(&explicit), Some(tool.clone()));
        assert_eq!(find_command_in(&explicit, OsStr::new("")), Some(tool));
        assert_eq!(find_command("/nonexistent/dir/mytool"), None);
        assert_eq!(find_command_in("/nonexistent/dir/mytool", OsStr::new("")), None);

        // A relative path with a separator must not be searched inside PATH directories.
        let nested_dir = dir.path().join("nested");
        std::fs::create_dir(&nested_dir).unwrap();
        let nested_tool = nested_dir.join(format!("subtool{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&nested_tool, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&nested_tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(find_command_in("nested/subtool", dir.path().as_os_str()), None);
    }

    #[test]
    fn data_dir_and_data_file_path_point_under_cli_tools() {
        let dir = data_dir().unwrap();
        assert_eq!(dir.file_name().and_then(OsStr::to_str), Some("cli-tools"));

        let file = data_file_path("cli-tools.db").unwrap();
        assert_eq!(file, dir.join("cli-tools.db"));
    }

    #[test]
    fn strip_ansi_codes_preserves_plain_brackets_and_bare_escape() {
        assert_eq!(strip_ansi_codes("[1080p] movie"), "[1080p] movie");
        assert_eq!(strip_ansi_codes("before\x1bafter"), "before\x1bafter");
    }

    #[test]
    fn glob_to_regex_source_handles_class_escapes_double_dash_commas_and_unclosed_delimiters() {
        let escaped_class = Regex::new(&glob_to_regex_source(r"[\]a]").unwrap()).unwrap();
        assert!(escaped_class.is_match("]"));
        assert!(escaped_class.is_match("a"));
        assert!(!escaped_class.is_match("b"));

        let escaped_dash = Regex::new(&glob_to_regex_source(r"[a\-z]").unwrap()).unwrap();
        assert!(escaped_dash.is_match("-"));
        assert!(!escaped_dash.is_match("b"));

        let double_dash = Regex::new(&glob_to_regex_source("[a--z]").unwrap()).unwrap();
        assert!(double_dash.is_match("a"));
        assert!(double_dash.is_match("-"));

        let double_star_mid = Regex::new(&glob_to_regex_source("a**b").unwrap()).unwrap();
        assert!(double_star_mid.is_match("a/foo/b"));
        assert!(!double_star_mid.is_match("a/foo/c"));

        let double_star_late = Regex::new(&glob_to_regex_source("abc**d").unwrap()).unwrap();
        assert!(double_star_late.is_match("abc/x/d"));
        assert!(!double_star_late.is_match("abc/x/e"));

        let literal_comma = Regex::new(&glob_to_regex_source("a,b.txt").unwrap()).unwrap();
        assert!(literal_comma.is_match("a,b.txt"));
        assert!(!literal_comma.is_match("a"));
        assert!(!literal_comma.is_match("b.txt"));

        assert_eq!(glob_to_regex_source("[abc"), None);
        assert_eq!(glob_to_regex_source("{a,b"), None);
        assert_eq!(glob_to_regex_source("[a\\"), None);
    }
}

#[cfg(test)]
mod test_file_name_problems {
    use super::*;

    #[test]
    fn accepts_ordinary_names() {
        for name in [
            "My Show",
            "clip.mp4",
            "Show (2024) [1080p]",
            ".hidden",
            "a.b.c",
            "ääni & ö",
            "console",
            "com10",
        ] {
            assert_eq!(file_name_problem(name), None, "{name}");
            assert_eq!(windows_file_name_problem(name), None, "{name}");
        }
    }

    #[test]
    fn accepts_a_name_of_255_bytes() {
        let name = "a".repeat(MAXIMUM_FILE_NAME_BYTES);
        assert_eq!(file_name_problem(&name), None);
    }

    #[test]
    fn refuses_a_name_longer_than_255_bytes() {
        let name = "a".repeat(MAXIMUM_FILE_NAME_BYTES + 1);
        assert_eq!(file_name_problem(&name), Some("is longer than 255 bytes"));
    }

    #[test]
    fn counts_the_utf8_bytes_of_a_multibyte_name() {
        // 128 characters of two bytes each are 256 bytes.
        let too_long = "ä".repeat(128);
        let fits = "ä".repeat(127);
        assert_eq!(too_long.chars().count(), 128);
        assert_eq!(file_name_problem(&too_long), Some("is longer than 255 bytes"));
        assert_eq!(file_name_problem(&fits), None);
    }

    #[test]
    fn refuses_empty_names_directory_references_and_separators_everywhere() {
        assert_eq!(file_name_problem(""), Some("is empty"));
        for name in [".", ".."] {
            assert_eq!(
                file_name_problem(name),
                Some("refers to a directory instead of naming one"),
                "{name}"
            );
        }
        for name in ["a/b", r"a\b", "/abs", "../escape", "nul\0byte"] {
            assert_eq!(file_name_problem(name), Some("contains a path separator"), "{name}");
        }
    }

    #[test]
    fn windows_refuses_its_forbidden_characters() {
        for name in [
            "a:b",
            "what?",
            "star*",
            "<tag>",
            "pipe|name",
            r#"say "hi""#,
            "tab\tname",
            "C:",
        ] {
            let problem = windows_file_name_problem(name).unwrap();
            assert!(problem.starts_with("contains a character"), "{name}: {problem}");
        }
    }

    #[test]
    fn windows_refuses_names_it_would_trim() {
        for name in ["Show.", "Show ", "Show. .", "clip.mp4 "] {
            assert_eq!(
                windows_file_name_problem(name),
                Some("ends with a space or a dot, which Windows removes"),
                "{name}"
            );
        }
        assert_eq!(windows_file_name_problem(" leading space"), None);
    }

    #[test]
    fn windows_refuses_reserved_device_names_with_and_without_an_extension() {
        for name in ["NUL", "nul", "Con", "aux.txt", "COM1", "lpt9.tar.gz", "prn .txt"] {
            assert_eq!(
                windows_file_name_problem(name),
                Some("is a device name that Windows reserves"),
                "{name}"
            );
        }
    }

    #[test]
    fn the_windows_rules_apply_only_on_windows() {
        let expected = if cfg!(windows) {
            Some("ends with a space or a dot, which Windows removes")
        } else {
            None
        };
        assert_eq!(file_name_problem("Show."), expected);
        assert_eq!(file_name_problem("a:b").is_some(), cfg!(windows));
    }
}

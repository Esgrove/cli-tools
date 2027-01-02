//! Match highlighting, path accessibility checks, and directory size helpers for `filefind`.

use cli_tools_common::replace_control_characters;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use colored::Colorize;
use filefind_common::FileEntry;
use filefind_common::is_network_path;

const CHECK_TIMEOUT: Duration = Duration::from_millis(250);

/// Search patterns lowercased once for highlighting every result of a search.
#[derive(Debug, Clone)]
pub struct HighlightPatterns {
    /// The non-empty patterns, lowercased per character to match how the text is lowercased.
    lowercase_patterns: Vec<String>,
}

/// Number of files under each directory of a search result, including subdirectories.
pub struct DirectoryFileCounts<'a> {
    /// File count keyed by every directory prefix that a file path continues with a separator.
    counts: HashMap<&'a str, usize>,
}

impl HighlightPatterns {
    /// Lowercase the non-empty `patterns` for repeated highlighting.
    pub fn new(patterns: &[&str]) -> Self {
        Self {
            lowercase_patterns: patterns
                .iter()
                .filter(|pattern| !pattern.is_empty())
                .map(|pattern| pattern.chars().flat_map(char::to_lowercase).collect())
                .collect(),
        }
    }

    /// Highlight every pattern within the given text, ignoring case, and replace its control characters.
    ///
    /// Finds all matches for all patterns, merges overlapping ranges, and highlights them.
    /// Returns a borrowed `Cow` if no matches are found,
    /// or an owned `Cow` with ANSI color codes applied to matched regions.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use std::borrow::Cow;
    ///
    /// // No patterns returns the original text borrowed
    /// let result = HighlightPatterns::new(&[]).highlight("hello world");
    /// assert!(matches!(result, Cow::Borrowed(_)));
    ///
    /// // No match also returns borrowed
    /// let result = HighlightPatterns::new(&["xyz"]).highlight("hello world");
    /// assert!(matches!(result, Cow::Borrowed(_)));
    ///
    /// // A match returns an owned string with highlighting
    /// let result = HighlightPatterns::new(&["hello"]).highlight("hello world");
    /// assert!(matches!(result, Cow::Owned(_)));
    /// ```
    pub fn highlight<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match replace_control_characters(text) {
            Cow::Borrowed(text) if self.lowercase_patterns.is_empty() => Cow::Borrowed(text),
            Cow::Borrowed(text) => highlight_lowercase_patterns(text, &self.lowercase_patterns),
            Cow::Owned(text) => Cow::Owned(highlight_lowercase_patterns(&text, &self.lowercase_patterns).into_owned()),
        }
    }
}

impl<'a> DirectoryFileCounts<'a> {
    /// Count every file once under each of its ancestor directory paths.
    ///
    /// A file counts for a directory when its full path starts with the directory path followed by "\\" or "/",
    /// so the prefix before every separator in the file path gets one count.
    pub fn new(files: &[&'a FileEntry]) -> Self {
        let mut counts: HashMap<&'a str, usize> = HashMap::new();
        for file in files {
            let full_path = file.full_path.as_str();
            for (separator_index, _) in full_path.match_indices(['\\', '/']) {
                if let Some(directory) = full_path.get(..separator_index) {
                    *counts.entry(directory).or_insert(0) += 1;
                }
            }
        }
        Self { counts }
    }

    /// Number of files under `directory`, including its subdirectories.
    pub fn get(&self, directory: &str) -> usize {
        self.counts.get(directory).copied().unwrap_or(0)
    }
}

/// Highlight multiple patterns within the given text, ignoring case.
///
/// Prepares the patterns for this one call. See [`HighlightPatterns::highlight`].
#[cfg(test)]
pub fn highlight_match<'a>(text: &'a str, patterns: &[&str]) -> Cow<'a, str> {
    HighlightPatterns::new(patterns).highlight(text)
}

/// Check if a directory is truly empty on the filesystem.
///
/// Returns `true` if the directory exists and contains no entries.
/// Returns `false` if the directory has contents, doesn't exist, or the check times out (250ms).
///
/// The check runs in a separate thread to avoid blocking on network paths.
///
/// # Examples
///
/// ```ignore
/// // A newly created temp directory is empty
/// let dir = std::env::temp_dir().join("filefind_test_empty");
/// std::fs::create_dir_all(&dir).unwrap();
/// assert!(is_directory_empty_on_disk(&dir.to_string_lossy()));
/// std::fs::remove_dir(&dir).unwrap();
/// ```
pub fn is_directory_empty_on_disk(path: &str) -> bool {
    let path = Path::new(path);
    if !is_network_path(path) {
        return path.read_dir().is_ok_and(|mut entries| entries.next().is_none());
    }

    let path = path.to_string_lossy().into_owned();
    let (sender, receiver) = mpsc::channel();

    thread::spawn(move || {
        let is_empty = Path::new(&path)
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none());
        let _ = sender.send(is_empty);
    });

    receiver.recv_timeout(CHECK_TIMEOUT).unwrap_or(false)
}

/// Check if a path is accessible with a timeout.
///
/// Returns `false` if the path doesn't exist or if the check takes longer than 250ms.
/// The check runs in a separate thread to avoid blocking on unresponsive network paths.
///
/// # Examples
///
/// ```ignore
/// assert!(check_path_accessible(&std::env::temp_dir().to_string_lossy()));
/// let missing_path = std::env::temp_dir().join("filefind_missing_path_example");
/// assert!(!check_path_accessible(&missing_path.to_string_lossy()));
/// ```
pub fn check_path_accessible(path: &str) -> bool {
    let path = Path::new(path);
    if !is_network_path(path) {
        return path.exists();
    }

    let path = path.to_string_lossy().into_owned();
    let (sender, receiver) = mpsc::channel();

    thread::spawn(move || {
        let exists = Path::new(&path).exists();
        let _ = sender.send(exists);
    });

    receiver.recv_timeout(CHECK_TIMEOUT).unwrap_or(false)
}

/// Check if a directory exists on disk with a timeout.
///
/// Returns `true` if the path exists and is a directory.
/// Returns `false` if it doesn't exist, is not a directory, or the check times out (250ms).
/// The check runs in a separate thread to avoid blocking on unresponsive network paths.
///
/// # Examples
///
/// ```ignore
/// assert!(check_directory_exists(&std::env::temp_dir().to_string_lossy()));
/// let missing_dir = std::env::temp_dir().join("filefind_missing_dir_example");
/// assert!(!check_directory_exists(&missing_dir.to_string_lossy()));
/// ```
pub fn check_directory_exists(path: &str) -> bool {
    let path = Path::new(path);
    if !is_network_path(path) {
        return path.is_dir();
    }

    let path = path.to_string_lossy().into_owned();
    let (sender, receiver) = mpsc::channel();

    thread::spawn(move || {
        let path = Path::new(&path);
        let exists = path.is_dir();
        let _ = sender.send(exists);
    });

    receiver.recv_timeout(CHECK_TIMEOUT).unwrap_or(false)
}

/// Calculate the total size of files under each directory.
///
/// Groups the given file entries by their parent directory and sums the file sizes for each directory.
///
/// # Examples
///
/// ```ignore
/// let file = FileEntry {
///     name: "readme.md".to_string(),
///     full_path: r"C:\project\readme.md".to_string(),
///     size: 1024,
///     is_directory: false,
///     ..Default::default()
/// };
/// let files = vec![&file];
/// let sizes = calculate_directory_sizes(&files);
/// assert_eq!(sizes.get(r"C:\project"), Some(&1024));
/// ```
pub fn calculate_directory_sizes(files: &[&FileEntry]) -> HashMap<String, u64> {
    let mut dir_sizes: HashMap<String, u64> = HashMap::new();

    for file in files {
        if let Some(parent) = PathBuf::from(&file.full_path).parent() {
            let parent_str = parent.to_string_lossy().to_string();
            *dir_sizes.entry(parent_str).or_insert(0) += file.size;
        }
    }

    dir_sizes
}

/// Count all matching files under a directory (including subdirectories).
///
/// Matches files whose `full_path` starts with the directory path followed by a separator (`\` or `/`).
///
/// # Examples
///
/// ```ignore
/// let file = FileEntry {
///     name: "readme.md".to_string(),
///     full_path: r"C:\project\src\readme.md".to_string(),
///     ..Default::default()
/// };
/// let files = vec![&file];
/// assert_eq!(count_files_under_directory(&files, r"C:\project"), 1);
/// assert_eq!(count_files_under_directory(&files, r"D:\other"), 0);
/// ```
#[cfg(test)]
pub fn count_files_under_directory(files: &[&FileEntry], dir_path: &str) -> usize {
    let dir_prefix_backslash = format!("{dir_path}\\");
    let dir_prefix_forward = format!("{dir_path}/");
    files
        .iter()
        .filter(|file| {
            file.full_path.starts_with(&dir_prefix_backslash) || file.full_path.starts_with(&dir_prefix_forward)
        })
        .count()
}

/// Highlight the matches of non-empty, already lowercased patterns within `text`.
fn highlight_lowercase_patterns<'a>(text: &'a str, patterns_lower: &[String]) -> Cow<'a, str> {
    // Lowercasing can change the UTF-8 byte length of a character (e.g. "Ⱥ" is 2 bytes, "ⱥ" is 3),
    // so match offsets in the lowercased text cannot be used to slice the original text directly.
    // For every byte of the lowercased text, record the byte span of the original character it came from.
    let mut text_lower = String::with_capacity(text.len());
    let mut original_spans: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (start, character) in text.char_indices() {
        let end = start + character.len_utf8();
        text_lower.extend(character.to_lowercase());
        original_spans.resize(text_lower.len(), (start, end));
    }

    // Collect all match ranges (start, end) for all patterns, in original text byte offsets
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for pattern_lower in patterns_lower {
        for (lower_start, matched) in text_lower.match_indices(pattern_lower.as_str()) {
            let lower_last = lower_start + matched.len() - 1;
            if let (Some(&(start, _)), Some(&(_, end))) =
                (original_spans.get(lower_start), original_spans.get(lower_last))
            {
                ranges.push((start, end));
            }
        }
    }

    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }

    // Sort by start position, then by end position (longer matches first)
    ranges.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));

    // Merge overlapping ranges
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                // Overlapping or adjacent, extend the range
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        } else {
            merged.push((start, end));
        }
    }

    // Build result with highlighted ranges
    let mut result = String::new();
    let mut last_end = 0;

    for (start, end) in merged {
        // Ranges come from `char_indices`, so they always fall on character boundaries
        let (Some(before), Some(matched_text)) = (text.get(last_end..start), text.get(start..end)) else {
            return Cow::Borrowed(text);
        };
        // Add text before the match
        result.push_str(before);
        // Add highlighted match using original case from text
        result.push_str(&matched_text.green().bold().to_string());
        last_end = end;
    }

    // Add remaining text
    result.push_str(text.get(last_end..).unwrap_or_default());
    Cow::Owned(result)
}
#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fs;

    use filefind_common::FileEntry;
    use tempfile::tempdir;

    use super::*;
    use crate::test_utils::{make_file, native_path};

    // ── highlight_match ───────────────────────────────────────────

    #[test]
    fn test_highlight_match_empty_patterns_returns_borrowed() {
        let text = "C:\\Users\\file.txt";
        let result = highlight_match(text, &[]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, text);
    }

    #[test]
    fn test_highlight_match_no_match_returns_borrowed() {
        let text = "C:\\Users\\file.txt";
        let result = highlight_match(text, &["nonexistent"]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, text);
    }

    #[test]
    fn test_highlight_match_with_match_returns_owned() {
        let text = "C:\\Users\\file.txt";
        let result = highlight_match(text, &["file"]);
        assert!(matches!(result, Cow::Owned(_)));
        // The result should contain the matched text (with or without ANSI codes depending on terminal)
        assert!(result.contains("file"));
    }

    #[test]
    fn test_highlight_match_case_insensitive() {
        let text = "MyDocument.TXT";
        let result = highlight_match(text, &["mydocument"]);
        assert!(matches!(result, Cow::Owned(_)));
        // Original case should be preserved in the highlighted output
        assert!(result.contains("MyDocument"));
    }

    #[test]
    fn test_highlight_match_multiple_patterns() {
        let text = "C:\\Users\\Documents\\report.pdf";
        let result = highlight_match(text, &["Users", "report"]);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains("Users"));
        assert!(result.contains("report"));
    }

    #[test]
    fn test_highlight_match_overlapping_patterns() {
        let text = "abcdef";
        // "bcd" and "cde" overlap
        let result = highlight_match(text, &["bcd", "cde"]);
        assert!(matches!(result, Cow::Owned(_)));
        // The merged highlight should cover "bcde"
        assert!(result.contains("bcde"));
    }

    #[test]
    fn test_highlight_match_multiple_occurrences() {
        let text = "test_test_test";
        let result = highlight_match(text, &["test"]);
        assert!(matches!(result, Cow::Owned(_)));
    }

    #[test]
    fn test_highlight_match_full_text_match() {
        let text = "hello";
        let result = highlight_match(text, &["hello"]);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains("hello"));
    }

    #[test]
    fn test_highlight_match_empty_text() {
        let result = highlight_match("", &["pattern"]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, "");
    }

    #[test]
    fn test_highlight_match_empty_text_empty_patterns() {
        let result = highlight_match("", &[]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, "");
    }

    #[test]
    fn test_highlight_match_adjacent_patterns() {
        let text = "abcd";
        // "ab" and "cd" are adjacent but not overlapping
        let result = highlight_match(text, &["ab", "cd"]);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains("ab"));
        assert!(result.contains("cd"));
    }

    #[test]
    fn test_highlight_match_pattern_at_start() {
        let text = "hello world";
        let result = highlight_match(text, &["hello"]);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains("hello"));
        assert!(result.contains(" world"));
    }

    #[test]
    fn test_highlight_match_pattern_at_end() {
        let text = "hello world";
        let result = highlight_match(text, &["world"]);
        assert!(matches!(result, Cow::Owned(_)));
        assert!(result.contains("world"));
    }

    /// Apply the same styling `highlight_match` uses to a matched segment.
    fn highlighted(text: &str) -> String {
        text.green().bold().to_string()
    }

    #[test]
    fn test_highlight_match_exact_output_preserves_case() {
        let result = highlight_match("MyDocument.TXT", &["document"]);
        assert_eq!(result, format!("My{}.TXT", highlighted("Document")));
    }

    #[test]
    fn test_highlight_match_empty_pattern_ignored() {
        let result = highlight_match("abc", &[""]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, "abc");

        let result = highlight_match("abc", &["", "b"]);
        assert_eq!(result, format!("a{}c", highlighted("b")));
    }

    #[test]
    fn test_highlight_match_lowercase_longer_than_original() {
        // "Ⱥ" is 2 bytes but lowercases to the 3-byte "ⱥ",
        // so match offsets must map back to character boundaries in the original text.
        let result = highlight_match("ȺȺ-report.txt", &["report"]);
        assert_eq!(result, format!("ȺȺ-{}.txt", highlighted("report")));
    }

    #[test]
    fn test_highlight_match_lowercase_longer_does_not_panic() {
        // Lowercased byte offsets can exceed the original text length when a character expands on lowercasing.
        let result = highlight_match("Ⱥx", &["x"]);
        assert_eq!(result, format!("Ⱥ{}", highlighted("x")));

        let result = highlight_match("ȺȺȺ", &["ⱥ"]);
        assert_eq!(result, highlighted("ȺȺȺ"));
    }

    #[test]
    fn test_highlight_match_lowercase_shorter_than_original() {
        // "ẞ" is 3 bytes but lowercases to the 2-byte "ß"
        let result = highlight_match("ẞẞ-file.txt", &["file"]);
        assert_eq!(result, format!("ẞẞ-{}.txt", highlighted("file")));
    }

    #[test]
    fn test_highlight_match_multi_char_lowercase() {
        // "İ" lowercases to two characters: "i" followed by a combining dot above
        let result = highlight_match("İstanbul.txt", &["stanbul"]);
        assert_eq!(result, format!("İ{}.txt", highlighted("stanbul")));

        let result = highlight_match("İstanbul.txt", &["İst"]);
        assert_eq!(result, format!("{}anbul.txt", highlighted("İst")));

        // A match covering only part of a character's lowercase form highlights the whole character
        let result = highlight_match("İstanbul.txt", &["i"]);
        assert_eq!(result, format!("{}stanbul.txt", highlighted("İ")));
    }

    #[test]
    fn test_highlight_match_non_ascii_case_insensitive() {
        let result = highlight_match("Ärger.txt", &["ÄRGER"]);
        assert_eq!(result, format!("{}.txt", highlighted("Ärger")));

        let result = highlight_match("ΟΔΟΣ.txt", &["ΟΔΟΣ"]);
        assert_eq!(result, format!("{}.txt", highlighted("ΟΔΟΣ")));
    }

    // ── calculate_directory_sizes ─────────────────────────────────

    #[test]
    fn test_calculate_directory_sizes_empty() {
        let files: Vec<&FileEntry> = Vec::new();
        let sizes = calculate_directory_sizes(&files);
        assert!(sizes.is_empty());
    }

    #[test]
    fn test_calculate_directory_sizes_single_file() {
        let file = make_file("test.txt", &native_path(&["Projects", "test.txt"]), 1024);
        let files: Vec<&FileEntry> = vec![&file];
        let sizes = calculate_directory_sizes(&files);
        assert_eq!(sizes.len(), 1);
        assert_eq!(
            *sizes.get(&native_path(&["Projects"])).expect("Missing directory"),
            1024
        );
    }

    #[test]
    fn test_calculate_directory_sizes_multiple_files_same_dir() {
        let file1 = make_file("a.txt", &native_path(&["Dir", "a.txt"]), 100);
        let file2 = make_file("b.txt", &native_path(&["Dir", "b.txt"]), 200);
        let file3 = make_file("c.txt", &native_path(&["Dir", "c.txt"]), 300);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2, &file3];
        let sizes = calculate_directory_sizes(&all_files);
        assert_eq!(sizes.len(), 1);
        assert_eq!(*sizes.get(&native_path(&["Dir"])).expect("Missing directory"), 600);
    }

    #[test]
    fn test_calculate_directory_sizes_multiple_directories() {
        let file1 = make_file("a.txt", &native_path(&["DirA", "a.txt"]), 100);
        let file2 = make_file("b.txt", &native_path(&["DirB", "b.txt"]), 200);
        let file3 = make_file("c.txt", &native_path(&["DirA", "c.txt"]), 50);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2, &file3];
        let sizes = calculate_directory_sizes(&all_files);
        assert_eq!(sizes.len(), 2);
        assert_eq!(*sizes.get(&native_path(&["DirA"])).expect("Missing DirA"), 150);
        assert_eq!(*sizes.get(&native_path(&["DirB"])).expect("Missing DirB"), 200);
    }

    #[test]
    fn test_calculate_directory_sizes_nested_directories() {
        let file1 = make_file("a.txt", &native_path(&["Parent", "Child", "a.txt"]), 100);
        let file2 = make_file("b.txt", &native_path(&["Parent", "b.txt"]), 200);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2];
        let sizes = calculate_directory_sizes(&all_files);
        assert_eq!(sizes.len(), 2);
        assert_eq!(
            *sizes.get(&native_path(&["Parent", "Child"])).expect("Missing Child"),
            100
        );
        assert_eq!(*sizes.get(&native_path(&["Parent"])).expect("Missing Parent"), 200);
    }

    #[test]
    fn test_calculate_directory_sizes_zero_size_file() {
        let file = make_file("empty.txt", &native_path(&["Dir", "empty.txt"]), 0);
        let files: Vec<&FileEntry> = vec![&file];
        let sizes = calculate_directory_sizes(&files);
        assert_eq!(*sizes.get(&native_path(&["Dir"])).expect("Missing directory"), 0);
    }

    #[test]
    fn test_calculate_directory_sizes_large_sizes() {
        let file1 = make_file("big1.bin", &native_path(&["Dir", "big1.bin"]), 5_000_000_000);
        let file2 = make_file("big2.bin", &native_path(&["Dir", "big2.bin"]), 5_000_000_000);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2];
        let sizes = calculate_directory_sizes(&all_files);
        assert_eq!(
            *sizes.get(&native_path(&["Dir"])).expect("Missing directory"),
            10_000_000_000
        );
    }

    // ── count_files_under_directory ───────────────────────────────

    #[test]
    fn test_count_files_under_directory_empty() {
        let files: Vec<&FileEntry> = Vec::new();
        assert_eq!(count_files_under_directory(&files, "C:\\Dir"), 0);
    }

    #[test]
    fn test_count_files_under_directory_direct_children() {
        let file1 = make_file("a.txt", "C:\\Dir\\a.txt", 100);
        let file2 = make_file("b.txt", "C:\\Dir\\b.txt", 200);
        let file3 = make_file("c.txt", "D:\\Other\\c.txt", 300);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2, &file3];
        assert_eq!(count_files_under_directory(&all_files, "C:\\Dir"), 2);
    }

    #[test]
    fn test_count_files_under_directory_nested_children() {
        let file1 = make_file("a.txt", "C:\\Dir\\sub1\\a.txt", 100);
        let file2 = make_file("b.txt", "C:\\Dir\\sub2\\b.txt", 200);
        let file3 = make_file("c.txt", "C:\\Dir\\c.txt", 300);
        let all_files: Vec<&FileEntry> = vec![&file1, &file2, &file3];
        assert_eq!(count_files_under_directory(&all_files, "C:\\Dir"), 3);
    }

    #[test]
    fn test_count_files_under_directory_no_match() {
        let file = make_file("a.txt", "C:\\Other\\a.txt", 100);
        let files: Vec<&FileEntry> = vec![&file];
        assert_eq!(count_files_under_directory(&files, "C:\\Dir"), 0);
    }

    #[test]
    fn test_count_files_under_directory_similar_prefix_no_false_match() {
        // "C:\DirExtra\a.txt" should NOT match "C:\Dir"
        let file = make_file("a.txt", "C:\\DirExtra\\a.txt", 100);
        let files: Vec<&FileEntry> = vec![&file];
        assert_eq!(count_files_under_directory(&files, "C:\\Dir"), 0);
    }

    #[test]
    fn test_count_files_under_directory_forward_slash() {
        let file = make_file("a.txt", "C:/Dir/a.txt", 100);
        let files: Vec<&FileEntry> = vec![&file];
        assert_eq!(count_files_under_directory(&files, "C:/Dir"), 1);
    }

    #[test]
    fn test_count_files_under_directory_deeply_nested() {
        let file = make_file("deep.txt", "C:\\Dir\\a\\b\\c\\d\\deep.txt", 100);
        let files: Vec<&FileEntry> = vec![&file];
        assert_eq!(count_files_under_directory(&files, "C:\\Dir"), 1);
    }

    // ── is_directory_empty_on_disk ────────────────────────────────

    #[test]
    fn test_is_directory_empty_on_disk_empty_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let empty_dir = temp.path().join("empty");
        fs::create_dir(&empty_dir).expect("Failed to create directory");
        assert!(is_directory_empty_on_disk(&empty_dir.to_string_lossy()));
    }

    #[test]
    fn test_is_directory_empty_on_disk_nonempty_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let dir = temp.path().join("nonempty");
        fs::create_dir(&dir).expect("Failed to create directory");
        fs::write(dir.join("file.txt"), "content").expect("Failed to write file");
        assert!(!is_directory_empty_on_disk(&dir.to_string_lossy()));
    }

    #[test]
    fn test_is_directory_empty_on_disk_nonexistent() {
        let temp = tempdir().expect("Failed to create temp directory");
        let missing_dir = temp.path().join("missing_subdir");
        assert!(!is_directory_empty_on_disk(&missing_dir.to_string_lossy()));
    }

    #[test]
    fn test_is_directory_empty_on_disk_with_subdirectory() {
        let temp = tempdir().expect("Failed to create temp directory");
        let dir = temp.path().join("has_subdir");
        fs::create_dir(&dir).expect("Failed to create directory");
        fs::create_dir(dir.join("subdir")).expect("Failed to create subdirectory");
        assert!(!is_directory_empty_on_disk(&dir.to_string_lossy()));
    }

    // ── check_path_accessible ─────────────────────────────────────

    #[test]
    fn test_check_path_accessible_existing_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        assert!(check_path_accessible(&temp.path().to_string_lossy()));
    }

    #[test]
    fn test_check_path_accessible_existing_file() {
        let temp = tempdir().expect("Failed to create temp directory");
        let file_path = temp.path().join("test.txt");
        fs::write(&file_path, "content").expect("Failed to write file");
        assert!(check_path_accessible(&file_path.to_string_lossy()));
    }

    #[test]
    fn test_check_path_accessible_nonexistent() {
        let temp = tempdir().expect("Failed to create temp directory");
        let missing_path = temp.path().join("missing_entry");
        assert!(!check_path_accessible(&missing_path.to_string_lossy()));
    }

    #[test]
    fn test_check_path_accessible_empty_string() {
        // Empty path should not be accessible
        assert!(!check_path_accessible(""));
    }

    // ── check_directory_exists ────────────────────────────────────

    #[test]
    fn test_check_directory_exists_real_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        assert!(check_directory_exists(&temp.path().to_string_lossy()));
    }

    #[test]
    fn test_check_directory_exists_file_not_dir() {
        let temp = tempdir().expect("Failed to create temp directory");
        let file_path = temp.path().join("file.txt");
        fs::write(&file_path, "content").expect("Failed to write file");
        // A file is not a directory
        assert!(!check_directory_exists(&file_path.to_string_lossy()));
    }

    #[test]
    fn test_check_directory_exists_nonexistent() {
        let temp = tempdir().expect("Failed to create temp directory");
        let missing_dir = temp.path().join("missing_subdir");
        assert!(!check_directory_exists(&missing_dir.to_string_lossy()));
    }

    #[test]
    fn test_check_directory_exists_subdirectory() {
        let temp = tempdir().expect("Failed to create temp directory");
        let sub = temp.path().join("subdir");
        fs::create_dir(&sub).expect("Failed to create subdirectory");
        assert!(check_directory_exists(&sub.to_string_lossy()));
    }

    #[test]
    fn test_check_directory_exists_empty_string() {
        assert!(!check_directory_exists(""));
    }
}

#[cfg(test)]
mod test_directory_file_counts {
    use filefind_common::FileEntry;

    use super::*;
    use crate::test_utils::make_file;

    fn files(paths: &[&str]) -> Vec<FileEntry> {
        paths.iter().map(|path| make_file("name", path, 1)).collect()
    }

    /// Count with the per-directory scan and the precomputed counts, asserting that they agree.
    fn count(files: &[&FileEntry], directory: &str) -> usize {
        let scanned = count_files_under_directory(files, directory);
        assert_eq!(DirectoryFileCounts::new(files).get(directory), scanned, "{directory}");
        scanned
    }

    #[test]
    fn counts_nested_files_under_every_ancestor() {
        let owned = files(&[
            r"C:\project\a.txt",
            r"C:\project\src\b.rs",
            r"C:\project\src\deep\c.rs",
            r"C:\other\d.txt",
        ]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        assert_eq!(count(&entries, "C:"), 4);
        assert_eq!(count(&entries, r"C:\project"), 3);
        assert_eq!(count(&entries, r"C:\project\src"), 2);
        assert_eq!(count(&entries, r"C:\project\src\deep"), 1);
        assert_eq!(count(&entries, r"C:\other"), 1);
    }

    #[test]
    fn sibling_prefix_directories_are_separate() {
        let owned = files(&[r"C:\foo\a.txt", r"C:\foobar\b.txt", r"C:\foobar\c.txt"]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        assert_eq!(count(&entries, r"C:\foo"), 1);
        assert_eq!(count(&entries, r"C:\foobar"), 2);
        assert_eq!(count(&entries, r"C:\fo"), 0);
    }

    #[test]
    fn both_separators_are_counted() {
        let owned = files(&[
            "C:/data/a.txt",
            r"C:\data\b.txt",
            r"C:\data/mixed\c.txt",
            "/home/me/d.txt",
        ]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        assert_eq!(count(&entries, "C:/data"), 1);
        assert_eq!(count(&entries, r"C:\data"), 2);
        assert_eq!(count(&entries, r"C:\data/mixed"), 1);
        assert_eq!(count(&entries, "/home"), 1);
        assert_eq!(count(&entries, ""), 1);
    }

    #[test]
    fn directory_without_files_counts_zero() {
        let owned = files(&[r"C:\full\a.txt"]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        assert_eq!(count(&entries, r"C:\empty"), 0);
        assert_eq!(count(&entries, r"C:\full\a.txt"), 0);
        assert_eq!(count(&[], r"C:\full"), 0);
    }

    #[test]
    fn doubled_and_trailing_separators_match_the_scan() {
        let owned = files(&[r"C:\a\\b.txt", r"C:\a\c\", "x/"]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        for directory in [r"C:\a", r"C:\a\", r"C:\a\c", "x", "C:", ""] {
            count(&entries, directory);
        }
    }

    #[test]
    fn duplicate_entries_count_twice() {
        let owned = files(&[r"C:\dup\a.txt", r"C:\dup\a.txt"]);
        let entries: Vec<&FileEntry> = owned.iter().collect();
        assert_eq!(count(&entries, r"C:\dup"), 2);
    }
}

#[cfg(test)]
mod test_highlight_patterns {
    use super::*;

    #[test]
    fn no_patterns_borrow_the_text() {
        let prepared = HighlightPatterns::new(&["", ""]);
        assert!(matches!(prepared.highlight("abc"), Cow::Borrowed("abc")));
    }

    #[test]
    fn highlights_multibyte_pattern_past_byte_offset_two() {
        let prepared = HighlightPatterns::new(&["ä"]);
        let rendered = prepared.highlight("xxxäyyy");
        assert!(matches!(rendered, Cow::Owned(_)));
        assert_eq!(cli_tools_common::strip_ansi_codes(&rendered), "xxxäyyy");
    }
}

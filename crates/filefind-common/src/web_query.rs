//! Shared web query, analytics, directory rollup, and pattern expansion types.
//!
//! These types are used by [`crate::MemoryIndex`] to execute filtered searches,
//! compute single-pass index analytics, and build directory size rollups,
//! as well as by the daemon IPC protocol and the `filefind-web` dashboard server.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::database::search::lowercase_for_search;
use crate::types::FileEntry;

/// Default maximum number of results returned by one web search page.
pub const DEFAULT_WEB_PAGE_SIZE: usize = 100;

/// Maximum allowed number of results returned by one web search page.
pub const MAX_WEB_PAGE_SIZE: usize = 500;

/// Maximum number of top extensions included in [`IndexAnalytics`].
pub const ANALYTICS_TOP_EXTENSIONS: usize = 25;

/// Maximum number of largest files included in [`IndexAnalytics`].
pub const ANALYTICS_TOP_FILES: usize = 50;

/// Maximum number of largest directories included in [`IndexAnalytics`].
pub const ANALYTICS_TOP_DIRECTORIES: usize = 50;

/// Maximum number of top duplicate groups included in [`DuplicateSummary`].
pub const ANALYTICS_TOP_DUPLICATES: usize = 50;

/// Parameters for a filtered, sorted, paginated web search against [`crate::MemoryIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchFilter {
    /// Raw search query string (may contain multiple whitespace-separated terms).
    pub query: String,
    /// Pattern matching mode.
    pub mode: SearchMode,
    /// Whether matching is case-sensitive.
    pub case_sensitive: bool,
    /// Whether all search terms must match (logical AND) instead of any term (logical OR).
    pub match_all: bool,
    /// Whether dot/space pattern variants are expanded for non-regex/non-glob terms.
    pub expand_dots: bool,
    /// Whether to include files, directories, or both.
    pub kind: EntryKindFilter,
    /// Restrict results to one volume ID when set.
    pub volume_id: Option<i64>,
    /// Restrict results to entries under this path prefix when set.
    pub path_prefix: Option<String>,
    /// Restrict files to these lowercase extensions (without leading `.`).
    pub extensions: Vec<String>,
    /// Restrict files to one [`FileCategory`] name (lowercase) when set.
    pub category: Option<String>,
    /// Minimum file size in bytes (inclusive) when set.
    pub min_size: Option<u64>,
    /// Maximum file size in bytes (inclusive) when set.
    pub max_size: Option<u64>,
    /// Minimum modification time in Unix seconds (inclusive) when set.
    pub modified_after_unix: Option<i64>,
    /// Maximum modification time in Unix seconds (inclusive) when set.
    pub modified_before_unix: Option<i64>,
    /// Field to sort matching entries by.
    pub sort_by: WebSortField,
    /// Direction to sort matching entries in.
    pub sort_dir: WebSortDirection,
    /// Zero-based page index.
    pub page: usize,
    /// Maximum entries per page (clamped to `1..=MAX_WEB_PAGE_SIZE`).
    pub page_size: usize,
}

/// One page of results returned by [`crate::MemoryIndex::search_filtered`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchPage {
    /// Matching file or directory entries for the requested page.
    pub entries: Vec<FileEntry>,
    /// Total number of entries matching the filter before pagination.
    pub total_matches: usize,
    /// Sum of byte sizes across all matching non-directory entries before pagination.
    pub total_matched_bytes: u64,
    /// Zero-based page index that was returned.
    pub page: usize,
    /// Effective page size used for this page.
    pub page_size: usize,
    /// Query execution time in milliseconds.
    pub duration_ms: u64,
}

/// Parameters for computing index analytics over [`crate::MemoryIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalyticsQuery {
    /// Restrict analytics to one volume ID, or `None` for the entire index.
    pub volume_id: Option<i64>,
    /// Current Unix timestamp in seconds used to bucket file ages.
    pub now_unix: i64,
}

/// Pre-aggregated index analytics computed in a single pass over [`crate::MemoryIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexAnalytics {
    /// Monotonic [`crate::MemoryIndex`] generation when this snapshot was computed.
    pub generation: u64,
    /// Optional volume filter applied to this analytics snapshot.
    pub volume_id: Option<i64>,
    /// Count of indexed non-directory files in scope.
    pub total_files: u64,
    /// Count of indexed directories in scope.
    pub total_directories: u64,
    /// Total bytes across all indexed non-directory files in scope.
    pub total_size: u64,
    /// Number of indexed volumes in scope.
    pub volume_count: u64,
    /// Size and count breakdown grouped by [`FileCategory`].
    pub categories: Vec<CategoryBreakdown>,
    /// Top extensions ordered by descending total byte size.
    pub top_extensions_by_size: Vec<ExtensionBreakdown>,
    /// Top extensions ordered by descending file count.
    pub top_extensions_by_count: Vec<ExtensionBreakdown>,
    /// File size distribution across logarithmic buckets.
    pub size_buckets: Vec<HistogramBucket>,
    /// File modification-age distribution across recency buckets.
    pub age_buckets: Vec<HistogramBucket>,
    /// Largest files ordered by descending byte size.
    pub largest_files: Vec<FileEntry>,
    /// Largest directories ordered by descending recursive byte size.
    pub largest_directories: Vec<DirectorySummary>,
    /// Summary of duplicate files sharing the same case-insensitive stem.
    pub duplicate_summary: DuplicateSummary,
}

/// Aggregated file count and byte total for one [`FileCategory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryBreakdown {
    /// Category slug (e.g. `"video"`, `"code"`).
    pub category: String,
    /// Human-readable category label.
    pub label: String,
    /// Number of files in this category.
    pub file_count: u64,
    /// Sum of file sizes in bytes.
    pub total_bytes: u64,
    /// Share of total bytes in basis points (`10_000` = 100.00%).
    pub share_bps: u16,
}

/// Aggregated file count and byte total for one file extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionBreakdown {
    /// Lowercase extension without leading dot, or `"(none)"` when missing.
    pub extension: String,
    /// Category slug for this extension.
    pub category: String,
    /// Number of files with this extension.
    pub file_count: u64,
    /// Sum of file sizes in bytes.
    pub total_bytes: u64,
    /// Share of total bytes in basis points (`10_000` = 100.00%).
    pub share_bps: u16,
}

/// One bucket in a size or age distribution histogram.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistogramBucket {
    /// Stable filter key for click-through links.
    pub key: String,
    /// Display label rendered on chart axes.
    pub label: String,
    /// Number of files falling into this bucket.
    pub count: u64,
    /// Total bytes of files falling into this bucket.
    pub total_bytes: u64,
}

/// Summary statistics for one large directory in [`IndexAnalytics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorySummary {
    /// Full path of the directory.
    pub full_path: String,
    /// Directory display name.
    pub name: String,
    /// Owning volume identifier.
    pub volume_id: i64,
    /// Total bytes of all descendant files recursively under this directory.
    pub recursive_bytes: u64,
    /// Bytes of files directly inside this directory.
    pub direct_bytes: u64,
    /// Recursive count of files under this directory.
    pub file_count: u64,
    /// Recursive count of subdirectories under this directory.
    pub directory_count: u64,
    /// Share of total scoped bytes in basis points (`10_000` = 100.00%).
    pub share_bps: u16,
}

/// Summary of duplicate file groups computed from case-insensitive file stems.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateSummary {
    /// Number of stems that have at least two files.
    pub group_count: u64,
    /// Total number of files belonging to duplicate groups.
    pub duplicate_file_count: u64,
    /// Bytes that could be reclaimed by keeping the single largest copy in each group.
    pub reclaimable_bytes: u64,
    /// Largest duplicate groups ordered by descending reclaimable bytes.
    pub top_groups: Vec<DuplicateGroupSummary>,
}

/// Compact summary for one duplicate stem group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroupSummary {
    /// Lowercase stem shared by all files in this group.
    pub stem: String,
    /// Number of files sharing this stem.
    pub file_count: u64,
    /// Sum of sizes across all files in this group.
    pub total_bytes: u64,
    /// Bytes reclaimable by keeping one copy.
    pub reclaimable_bytes: u64,
    /// Representative paths from this duplicate group (up to 5).
    pub sample_paths: Vec<String>,
}

/// Cached recursive size rollup for every directory in a volume or across the whole index.
#[derive(Debug, Clone, Default)]
pub struct DirectoryRollup {
    /// Index generation when this rollup was built.
    pub generation: u64,
    /// Volume filter this rollup covers (`None` means all volumes).
    pub volume_id: Option<i64>,
    /// Per-directory totals keyed by normalized directory path.
    pub directories: HashMap<String, DirectoryRollupStats>,
}

/// Recursive and direct totals for one directory path inside [`DirectoryRollup`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirectoryRollupStats {
    /// Display path with original casing.
    pub display_path: String,
    /// Owning volume identifier.
    pub volume_id: i64,
    /// Total bytes of all descendant files recursively under this directory.
    pub recursive_bytes: u64,
    /// Bytes of files directly inside this directory.
    pub direct_bytes: u64,
    /// Recursive count of files under this directory.
    pub file_count: u64,
    /// Recursive count of subdirectories under this directory.
    pub directory_count: u64,
}

/// Parameters for listing one directory level with rolled-up recursive sizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListQuery {
    /// Target directory path to inspect, or `None` to list top-level volumes.
    pub path: Option<String>,
    /// Optional volume ID restriction.
    pub volume_id: Option<i64>,
    /// Field to sort child entries by.
    pub sort_by: WebSortField,
    /// Direction to sort child entries in.
    pub sort_dir: WebSortDirection,
    /// Maximum number of child rows to return (`0` uses default limit of 500).
    pub limit: usize,
}

/// Directory listing returned by [`crate::MemoryIndex::list_directory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryListing {
    /// Currently inspected directory path (`None` at the root volumes overview).
    pub current_path: Option<String>,
    /// Volume ID containing `current_path`, when inside a volume.
    pub volume_id: Option<i64>,
    /// Parent directory path for stepping up one level (`None` at the top level).
    pub parent_path: Option<String>,
    /// Breadcrumb trail from root down to `current_path`.
    pub breadcrumbs: Vec<BreadcrumbSegment>,
    /// Total recursive bytes represented by this listing.
    pub total_bytes: u64,
    /// Total recursive file count represented by this listing.
    pub total_files: u64,
    /// Total recursive directory count represented by this listing.
    pub total_directories: u64,
    /// Direct children (subdirectories and files) of `current_path`, sorted as requested.
    pub children: Vec<DirectoryNode>,
    /// Total number of direct children before truncation to `limit`.
    pub total_children: usize,
}

/// One child row inside a [`DirectoryListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryNode {
    /// Entry display name (file name, folder name, or volume mount label).
    pub name: String,
    /// Full path to this entry.
    pub full_path: String,
    /// Owning volume identifier.
    pub volume_id: i64,
    /// Whether this child is a directory or volume root that can be drilled into.
    pub is_directory: bool,
    /// Effective size in bytes (file size for files, recursive total for directories).
    pub size: u64,
    /// Direct file bytes inside this node (equal to `size` for files).
    pub direct_bytes: u64,
    /// Recursive file count (`1` for files, descendant count for directories).
    pub file_count: u64,
    /// Recursive subdirectory count (`0` for files).
    pub directory_count: u64,
    /// Optional modification time as Unix seconds.
    pub modified_unix: Option<i64>,
    /// Share of the parent listing's total bytes in basis points (`10_000` = 100.00%).
    pub share_bps: u16,
}

/// One clickable breadcrumb segment in a directory drill-down view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreadcrumbSegment {
    /// Short display label for this path component.
    pub label: String,
    /// Full path navigated to when clicking this segment.
    pub path: String,
}

/// Pattern matching mode for index search requests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// Treat patterns containing `*` or `?` as globs and all others as file name substrings.
    #[default]
    Auto,
    /// Substring match against file names.
    Name,
    /// Glob wildcard match against file names.
    Glob,
    /// Regular expression match against file names.
    Regex,
    /// Exact match against file names.
    ExactName,
    /// Substring match against full paths.
    Path,
}

/// Entry kind filter for web searches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKindFilter {
    /// Include both files and directories.
    #[default]
    All,
    /// Include only non-directory files.
    Files,
    /// Include only directories.
    Directories,
}

/// Sort key for web search results and directory listings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSortField {
    /// Sort by entry display name.
    Name,
    /// Sort by size in bytes (recursive size for directory explorer rows).
    #[default]
    Size,
    /// Sort by modification timestamp.
    Modified,
    /// Sort by full path.
    Path,
    /// Sort by lowercase file extension.
    Extension,
}

/// Sort direction for web search results and directory listings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSortDirection {
    /// Ascending order.
    Asc,
    /// Descending order.
    #[default]
    Desc,
}

/// High-level semantic file category derived from a file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    /// Video media files.
    Video,
    /// Audio media files.
    Audio,
    /// Raster and vector images.
    Image,
    /// Compressed archives and disk images.
    Archive,
    /// Office, PDF, and prose documents.
    Document,
    /// Source code, configs, and scripts.
    Code,
    /// Binaries, installers, and libraries.
    Executable,
    /// Databases, datasets, and structured dumps.
    Data,
    /// All remaining extensions and extensionless files.
    Other,
}

impl Default for WebSearchFilter {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: SearchMode::Auto,
            case_sensitive: false,
            match_all: true,
            expand_dots: true,
            kind: EntryKindFilter::All,
            volume_id: None,
            path_prefix: None,
            extensions: Vec::new(),
            category: None,
            min_size: None,
            max_size: None,
            modified_after_unix: None,
            modified_before_unix: None,
            sort_by: WebSortField::Name,
            sort_dir: WebSortDirection::Asc,
            page: 0,
            page_size: DEFAULT_WEB_PAGE_SIZE,
        }
    }
}

impl Default for DirectoryListQuery {
    fn default() -> Self {
        Self {
            path: None,
            volume_id: None,
            sort_by: WebSortField::Size,
            sort_dir: WebSortDirection::Desc,
            limit: 500,
        }
    }
}

impl FileCategory {
    /// All file categories in stable display order.
    pub const ALL: [Self; 9] = [
        Self::Video,
        Self::Audio,
        Self::Image,
        Self::Archive,
        Self::Document,
        Self::Code,
        Self::Executable,
        Self::Data,
        Self::Other,
    ];

    /// Parse a category slug case-insensitively.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "video" => Some(Self::Video),
            "audio" => Some(Self::Audio),
            "image" | "images" => Some(Self::Image),
            "archive" | "archives" => Some(Self::Archive),
            "document" | "documents" => Some(Self::Document),
            "code" => Some(Self::Code),
            "executable" | "binaries" | "binary" => Some(Self::Executable),
            "data" => Some(Self::Data),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// Return the stable lowercase slug for this category.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Image => "image",
            Self::Archive => "archive",
            Self::Document => "document",
            Self::Code => "code",
            Self::Executable => "executable",
            Self::Data => "data",
            Self::Other => "other",
        }
    }

    /// Return the human-readable display label for this category.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Image => "Images",
            Self::Archive => "Archives",
            Self::Document => "Documents",
            Self::Code => "Code",
            Self::Executable => "Binaries",
            Self::Data => "Data",
            Self::Other => "Other",
        }
    }
}

/// Expand search patterns containing dots or spaces into alternative separator variants.
///
/// For individual patterns:
/// - `some.name` becomes `["some.name", "some name", "somename"]`
/// - `some name` becomes `["some name", "some.name", "somename"]`
///
/// When multiple simple patterns are given (no dots, spaces, or globs),
/// also adds combined forms:
/// - `["some", "name"]` becomes `["some", "name", "somename", "some.name"]`
#[must_use]
pub fn expand_dot_patterns(patterns: &[String]) -> Vec<String> {
    let mut expanded = Vec::new();

    for pattern in patterns {
        expanded.push(pattern.clone());

        if pattern.contains('*') || pattern.contains('?') {
            continue;
        }

        if pattern.contains('.') {
            let space_variant = pattern.replace('.', " ");
            if !space_variant.is_empty() && space_variant != *pattern {
                expanded.push(space_variant);
            }

            let empty_variant = pattern.replace('.', "");
            if !empty_variant.is_empty() && empty_variant != *pattern {
                expanded.push(empty_variant);
            }
        } else if pattern.contains(' ') {
            let dot_variant = pattern.replace(' ', ".");
            if !dot_variant.is_empty() && dot_variant != *pattern {
                expanded.push(dot_variant);
            }

            let empty_variant = pattern.replace(' ', "");
            if !empty_variant.is_empty() && empty_variant != *pattern {
                expanded.push(empty_variant);
            }
        }
    }

    let simple_patterns: Vec<&str> = patterns
        .iter()
        .filter(|pattern| {
            !pattern.contains('*') && !pattern.contains('?') && !pattern.contains('.') && !pattern.contains(' ')
        })
        .map(String::as_str)
        .collect();

    if simple_patterns.len() > 1 {
        let concatenated: String = simple_patterns.concat();
        if !expanded.contains(&concatenated) {
            expanded.push(concatenated);
        }

        let dot_joined = simple_patterns.join(".");
        if !expanded.contains(&dot_joined) {
            expanded.push(dot_joined);
        }
    }

    expanded
}

/// Extract the lowercase file extension (without leading `.`) from a file name.
///
/// Leading-dot dotfiles without another dot (such as `.gitignore`) return `""`.
#[must_use]
pub fn extract_extension_lower(file_name: &str) -> String {
    let Some(dot_index) = file_name.rfind('.') else {
        return String::new();
    };
    if dot_index == 0 {
        return String::new();
    }
    file_name
        .get(dot_index + 1..)
        .filter(|ext| !ext.is_empty())
        .map_or_default(lowercase_for_search)
}

/// Classify a lowercase file extension (without leading `.`) into a [`FileCategory`].
#[must_use]
pub fn classify_extension(extension_lower: &str) -> FileCategory {
    match extension_lower {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "m2ts" | "vob" | "3gp"
        | "ogv" => FileCategory::Video,
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "aiff" | "alac" | "mid" | "midi" => {
            FileCategory::Audio
        }
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tif" | "tiff" | "heic" | "heif" | "avif"
        | "raw" | "cr2" | "nef" | "arw" | "dng" | "psd" => FileCategory::Image,
        "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4" | "iso" | "dmg" | "cab" | "img"
        | "pkg" => FileCategory::Archive,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf" | "txt" | "md"
        | "markdown" | "epub" | "mobi" | "srt" | "ass" | "vtt" => FileCategory::Document,
        "rs" | "py" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "go" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp"
        | "cs" | "java" | "kt" | "swift" | "rb" | "php" | "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "html"
        | "htm" | "css" | "scss" | "less" | "json" | "toml" | "yaml" | "yml" | "xml" | "ini" | "cfg" | "conf"
        | "lock" | "cmake" | "makefile" | "gradle" | "nix" | "lua" | "zig" | "r" | "jl" | "dart" => FileCategory::Code,
        "exe" | "msi" | "dll" | "so" | "dylib" | "app" | "bin" | "deb" | "rpm" | "apk" | "wasm" | "o" | "obj" | "a"
        | "lib" | "sys" => FileCategory::Executable,
        "db" | "sqlite" | "sqlite3" | "redb" | "parquet" | "arrow" | "csv" | "tsv" | "sql" | "jsonl" | "ndjson"
        | "avro" | "orc" | "hdf5" | "h5" | "npy" | "npz" | "pkl" | "pickle" | "safetensors" | "gguf" | "onnx"
        | "binlog" | "log" => FileCategory::Data,
        _ => FileCategory::Other,
    }
}

/// Convert a `(part, total)` ratio into basis points (`0..=10_000`).
#[must_use]
pub fn compute_share_bps(part: u64, total: u64) -> u16 {
    if total == 0 || part == 0 {
        return 0;
    }
    let scaled = u128::from(part)
        .saturating_mul(10_000)
        .saturating_add(u128::from(total) / 2)
        / u128::from(total);
    u16::try_from(scaled.min(10_000)).unwrap_or(10_000)
}

/// Normalize a directory path into a canonical lookup key for [`DirectoryRollup`].
///
/// Strips trailing slashes
/// (while keeping drive roots like `c:\`, UNC roots like `\\server\share`, and the Unix root `/`).
/// Preserves exact casing for Unix-style paths and lowercases Windows drive and UNC paths.
#[must_use]
pub fn normalize_directory_key(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    if crate::scope::is_unix_path_key(trimmed) {
        let without_trailing = trimmed.trim_end_matches('/');
        if without_trailing.is_empty() {
            return "/".to_string();
        }
        return without_trailing.to_string();
    }
    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    if without_trailing.is_empty() {
        return "/".to_string();
    }
    if is_bare_drive_prefix(without_trailing) {
        return format!("{}\\", without_trailing.to_ascii_lowercase());
    }
    without_trailing.to_lowercase()
}

/// Return the parent directory of `path`, preserving its separator style, or `None` at a root.
#[must_use]
pub fn parent_directory_of(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    if crate::scope::is_unix_path_key(trimmed) {
        let without_trailing = trimmed.trim_end_matches('/');
        if without_trailing.is_empty() {
            return None;
        }
        let split_index = without_trailing.rfind('/')?;
        if split_index == 0 {
            return Some("/".to_string());
        }
        return without_trailing.get(..split_index).map(str::to_string);
    }

    let without_trailing = trimmed.trim_end_matches(['\\', '/']);
    if without_trailing.is_empty() || is_bare_drive_prefix(without_trailing) {
        return None;
    }
    // UNC root like "\\server\share"
    if let Some(unc_rest) = without_trailing.strip_prefix(r"\\") {
        let separator_count = unc_rest.matches('\\').count();
        if separator_count <= 1 {
            return None;
        }
    }

    let split_index = without_trailing.rfind(['\\', '/'])?;
    if split_index == 0 {
        return Some("/".to_string());
    }
    let parent = without_trailing.get(..split_index)?;
    if is_bare_drive_prefix(parent) {
        let separator = if without_trailing.as_bytes().get(split_index) == Some(&b'/') {
            '/'
        } else {
            '\\'
        };
        return Some(format!("{parent}{separator}"));
    }
    Some(parent.to_string())
}

/// Build clickable breadcrumb segments from the root down to `path`.
#[must_use]
pub fn build_breadcrumbs(path: &str) -> Vec<BreadcrumbSegment> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut chain = Vec::new();
    let mut cursor = Some(trimmed.to_string());
    while let Some(current) = cursor {
        let label = breadcrumb_label(&current);
        let parent = parent_directory_of(&current);
        chain.push(BreadcrumbSegment { label, path: current });
        cursor = parent;
    }
    chain.reverse();
    chain
}

/// Return whether `text` is a two-byte Windows drive prefix such as `"C:"`.
const fn is_bare_drive_prefix(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
}

/// Format a concise display label for one breadcrumb path segment.
fn breadcrumb_label(path: &str) -> String {
    if path == "/" {
        return "/".to_string();
    }
    if crate::scope::is_unix_path_key(path) {
        let without_trailing = path.trim_end_matches('/');
        return without_trailing
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .unwrap_or(path)
            .to_string();
    }
    let without_trailing = path.trim_end_matches(['\\', '/']);
    if is_bare_drive_prefix(without_trailing) {
        return path.to_string();
    }
    if let Some(unc_rest) = without_trailing.strip_prefix(r"\\")
        && unc_rest.matches('\\').count() <= 1
    {
        return without_trailing.to_string();
    }
    without_trailing
        .rsplit(['\\', '/'])
        .next()
        .filter(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
mod test_expand_dot_patterns {
    use super::*;

    #[test]
    fn expands_single_dot_into_space_and_joined_variants() {
        let patterns = vec!["some.name".to_string()];
        assert_eq!(
            expand_dot_patterns(&patterns),
            vec!["some.name", "some name", "somename"]
        );
    }

    #[test]
    fn expands_space_into_dot_and_joined_variants() {
        let patterns = vec!["some name".to_string()];
        assert_eq!(
            expand_dot_patterns(&patterns),
            vec!["some name", "some.name", "somename"]
        );
    }

    #[test]
    fn skips_glob_patterns_from_expansion() {
        let patterns = vec!["*.mkv".to_string(), "file?.txt".to_string()];
        assert_eq!(expand_dot_patterns(&patterns), vec!["*.mkv", "file?.txt"]);
    }

    #[test]
    fn combines_multiple_simple_patterns() {
        let patterns = vec!["some".to_string(), "name".to_string()];
        assert_eq!(
            expand_dot_patterns(&patterns),
            vec!["some", "name", "somename", "some.name"]
        );
    }
}

#[cfg(test)]
mod test_classification_and_paths {
    use super::*;

    #[test]
    fn extracts_lowercase_extension_and_handles_dotfiles() {
        assert_eq!(extract_extension_lower("Movie.2026.MKV"), "mkv");
        assert_eq!(extract_extension_lower("song.ÄÖ"), "äö");
        assert_eq!(extract_extension_lower(".gitignore"), "");
        assert_eq!(extract_extension_lower("Makefile"), "");
        assert_eq!(extract_extension_lower("trailing."), "");
    }

    #[test]
    fn classifies_common_extensions() {
        assert_eq!(classify_extension("mkv"), FileCategory::Video);
        assert_eq!(classify_extension("flac"), FileCategory::Audio);
        assert_eq!(classify_extension("png"), FileCategory::Image);
        assert_eq!(classify_extension("zst"), FileCategory::Archive);
        assert_eq!(classify_extension("pdf"), FileCategory::Document);
        assert_eq!(classify_extension("rs"), FileCategory::Code);
        assert_eq!(classify_extension("exe"), FileCategory::Executable);
        assert_eq!(classify_extension("redb"), FileCategory::Data);
        assert_eq!(classify_extension("unknown_ext"), FileCategory::Other);
    }

    #[test]
    fn computes_basis_points_safely() {
        assert_eq!(compute_share_bps(0, 100), 0);
        assert_eq!(compute_share_bps(50, 0), 0);
        assert_eq!(compute_share_bps(1, 4), 2_500);
        assert_eq!(compute_share_bps(100, 100), 10_000);
        assert_eq!(compute_share_bps(200, 100), 10_000);
    }

    #[test]
    fn computes_parent_and_breadcrumbs_for_windows_unix_and_unc_paths() {
        assert_eq!(
            parent_directory_of(r"C:\Users\Media\Movies"),
            Some(r"C:\Users\Media".to_string())
        );
        assert_eq!(parent_directory_of(r"C:\Users"), Some(r"C:\".to_string()));
        assert_eq!(parent_directory_of(r"C:\"), None);

        assert_eq!(parent_directory_of("/mnt/media/movies"), Some("/mnt/media".to_string()));
        assert_eq!(parent_directory_of("/mnt"), Some("/".to_string()));
        assert_eq!(parent_directory_of("/"), None);

        assert_eq!(
            parent_directory_of(r"\\nas\media\movies"),
            Some(r"\\nas\media".to_string())
        );
        assert_eq!(parent_directory_of(r"\\nas\media"), None);

        let crumbs = build_breadcrumbs(r"C:\Users\Media");
        assert_eq!(crumbs.len(), 3);
        assert_eq!(crumbs[0].path, r"C:\");
        assert_eq!(crumbs[1].label, "Users");
        assert_eq!(crumbs[2].label, "Media");
    }
}

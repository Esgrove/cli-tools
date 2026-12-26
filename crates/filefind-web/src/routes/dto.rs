//! HTTP request/response DTOs, query parameters, Askama template, and filter conversion helpers for the web routes.

use std::time::{SystemTime, UNIX_EPOCH};

use askama::Template;
use filefind_common::{
    CategoryBreakdown, DirectoryNode, DirectorySummary, DuplicateSummary, EntryKindFilter, ExtensionBreakdown,
    FileCategory, FileEntry, HistogramBucket, SearchMode, WebSearchFilter, WebSortDirection, WebSortField,
};
use serde::{Deserialize, Serialize};

use crate::errors::ApiError;
use crate::source::{DaemonStatusSnapshot, DataSourceKind, VolumeOverviewRow};
use crate::state::AppState;

/// Structured health and capability payload returned by `GET /api/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebHealthResponse {
    /// Service marker identifying `filefind-web`.
    pub service: String,
    /// Health status string (`"ok"`).
    pub status: String,
    /// Active backend data source mode.
    pub source: DataSourceKind,
    /// Monotonic index generation currently served.
    pub generation: u64,
    /// Whether file move and trash mutations are enabled.
    pub allow_mutations: bool,
    /// Canonical database identity string, when known.
    pub database_id: Option<String>,
}

/// Askama template for the main web UI shell (`GET /`).
#[derive(Template)]
#[template(path = "index.html")]
pub(super) struct IndexTemplate<'a> {
    pub(super) csrf_token: &'a str,
    pub(super) allow_mutations: bool,
    pub(super) default_page_size: usize,
    pub(super) theme_bootstrap_js: String,
}

/// Combined payload returned by `GET /api/overview`.
#[derive(Debug, Serialize)]
pub(super) struct OverviewResponse {
    pub(super) status: DaemonStatusSnapshot,
    pub(super) total_files: u64,
    pub(super) total_directories: u64,
    pub(super) total_bytes: u64,
    pub(super) generation: u64,
    pub(super) volumes: Vec<VolumeOverviewRow>,
    pub(super) categories: Vec<CategoryBreakdown>,
    pub(super) category_donut_svg: String,
    pub(super) top_directories: Vec<DirectorySummaryDto>,
    pub(super) duplicates: DuplicateSummary,
}

/// Payload returned by `GET /api/metrics/filetypes`.
#[derive(Debug, Serialize)]
pub(super) struct FiletypesMetricsResponse {
    pub(super) generation: u64,
    pub(super) total_files: u64,
    pub(super) total_bytes: u64,
    pub(super) by_count: bool,
    pub(super) categories: Vec<CategoryBreakdown>,
    pub(super) extensions: Vec<ExtensionBreakdown>,
    pub(super) extensions_chart_svg: String,
    pub(super) category_donut_svg: String,
}

/// Payload returned by `GET /api/metrics/distributions`.
#[derive(Debug, Serialize)]
pub(super) struct DistributionsMetricsResponse {
    pub(super) generation: u64,
    pub(super) total_files: u64,
    pub(super) total_bytes: u64,
    pub(super) by_bytes: bool,
    pub(super) size_histogram: Vec<HistogramBucket>,
    pub(super) age_histogram: Vec<HistogramBucket>,
    pub(super) size_histogram_svg: String,
    pub(super) age_histogram_svg: String,
    pub(super) largest_files: Vec<LargestFileDto>,
    pub(super) largest_directories: Vec<DirectorySummaryDto>,
    pub(super) duplicates: DuplicateSummary,
}

/// Top directory summary DTO with mapped display path.
#[derive(Debug, Serialize)]
pub(super) struct DirectorySummaryDto {
    pub(super) name: String,
    pub(super) full_path: String,
    pub(super) display_path: String,
    pub(super) volume_id: i64,
    pub(super) size: u64,
    pub(super) direct_bytes: u64,
    pub(super) file_count: u64,
    pub(super) directory_count: u64,
    pub(super) share_bps: u16,
}

/// Directory node DTO with both raw indexed path and mapped display path.
#[derive(Debug, Serialize)]
pub(super) struct DirectoryNodeDto {
    pub(super) name: String,
    pub(super) full_path: String,
    pub(super) display_path: String,
    pub(super) is_directory: bool,
    pub(super) size: u64,
    pub(super) direct_bytes: u64,
    pub(super) file_count: u64,
    pub(super) directory_count: u64,
    pub(super) modified_time: Option<i64>,
    pub(super) volume_id: i64,
    pub(super) share_bps: u16,
}

/// Largest file DTO with both raw indexed path and mapped display path.
#[derive(Debug, Serialize)]
pub(super) struct LargestFileDto {
    pub(super) name: String,
    pub(super) full_path: String,
    pub(super) display_path: String,
    pub(super) size: u64,
    pub(super) modified_time: Option<i64>,
    pub(super) volume_id: i64,
}

/// Directory explorer payload returned by `GET /api/explorer`.
#[derive(Debug, Serialize)]
pub(super) struct ExplorerResponse {
    pub(super) current_path: String,
    pub(super) display_path: String,
    pub(super) parent_path: Option<String>,
    pub(super) breadcrumbs: Vec<filefind_common::BreadcrumbSegment>,
    pub(super) total_size: u64,
    pub(super) total_files: u64,
    pub(super) total_directories: u64,
    pub(super) children: Vec<DirectoryNodeDto>,
    pub(super) total_children: usize,
    pub(super) generation: u64,
}

/// One search result row returned by `GET /api/search`.
#[derive(Debug, Serialize)]
pub(super) struct SearchResultDto {
    pub(super) name: String,
    pub(super) full_path: String,
    pub(super) display_path: String,
    pub(super) is_directory: bool,
    pub(super) size: u64,
    pub(super) modified_time: Option<i64>,
    pub(super) volume_id: i64,
    pub(super) extension: String,
    pub(super) category: String,
}

/// Paginated search payload returned by `GET /api/search`.
#[derive(Debug, Serialize)]
pub(super) struct SearchResponse {
    pub(super) items: Vec<SearchResultDto>,
    pub(super) total_matches: usize,
    pub(super) total_bytes: u64,
    pub(super) page: usize,
    pub(super) page_size: usize,
    pub(super) offset: usize,
    pub(super) limit: usize,
    pub(super) generation: u64,
    pub(super) elapsed_ms: u64,
}

/// Generic acknowledgement returned by control endpoints (`rescan`, `pause`, `resume`, `prune`, `refresh`, `reveal`).
#[derive(Debug, Serialize)]
pub(super) struct ActionMessageResponse {
    pub(super) ok: bool,
    pub(super) message: String,
    pub(super) generation: Option<u64>,
}

/// Query parameters for `GET /api/metrics/filetypes` and `GET /api/metrics/distributions`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct MetricsQueryParams {
    pub(super) volume_id: Option<i64>,
    pub(super) metric: Option<String>,
}

/// Query parameters for `GET /api/explorer`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ExplorerQueryParams {
    pub(super) path: Option<String>,
    pub(super) volume_id: Option<i64>,
    pub(super) sort: Option<String>,
    pub(super) dir: Option<String>,
    pub(super) limit: Option<usize>,
}

/// Query parameters for `GET /api/search`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct SearchQueryParams {
    pub(super) q: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) volume_id: Option<i64>,
    pub(super) path_prefix: Option<String>,
    pub(super) ext: Option<String>,
    pub(super) category: Option<String>,
    pub(super) min_size: Option<u64>,
    pub(super) max_size: Option<u64>,
    pub(super) modified_after: Option<i64>,
    pub(super) modified_before: Option<i64>,
    pub(super) or: Option<bool>,
    pub(super) case_sensitive: Option<bool>,
    pub(super) expand_dots: Option<bool>,
    pub(super) sort: Option<String>,
    pub(super) dir: Option<String>,
    pub(super) page: Option<usize>,
    pub(super) offset: Option<usize>,
    pub(super) limit: Option<usize>,
}

/// Request body for `POST /api/files/reveal`.
#[derive(Debug, Deserialize)]
pub(super) struct RevealRequest {
    pub(super) path: String,
}

/// Request body for `POST /api/files/trash`.
#[derive(Debug, Deserialize)]
pub(super) struct TrashRequest {
    pub(super) paths: Vec<String>,
}

/// Request body for `POST /api/files/move`.
#[derive(Debug, Deserialize)]
pub(super) struct MoveRequest {
    pub(super) paths: Vec<String>,
    pub(super) destination_dir: String,
    #[serde(default)]
    pub(super) overwrite: bool,
}

/// Build a [`WebSearchFilter`] from URL query parameters.
///
/// # Errors
/// Returns an error if the category is not a known category.
pub(super) fn build_search_filter(
    params: &SearchQueryParams,
    default_page_size: usize,
) -> Result<WebSearchFilter, ApiError> {
    let extensions = params.ext.as_deref().map_or_default(|raw| {
        raw.split(',')
            .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
    });

    let category = params
        .category
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            FileCategory::parse(value)
                .map(|category| category.as_str().to_string())
                .ok_or_else(|| {
                    ApiError::BadRequest(format!(
                        "Unknown category \"{value}\", expected one of: {}",
                        FileCategory::ALL.map(FileCategory::as_str).join(", ")
                    ))
                })
        })
        .transpose()?;
    let mode = match params.mode.as_deref() {
        Some("glob") => SearchMode::Glob,
        Some("regex") => SearchMode::Regex,
        Some("exact") => SearchMode::ExactName,
        Some("path") => SearchMode::Path,
        Some("name" | "substring") => SearchMode::Name,
        _ => SearchMode::Auto,
    };
    let kind = match params.kind.as_deref() {
        Some("files") => EntryKindFilter::Files,
        Some("directories" | "dirs") => EntryKindFilter::Directories,
        _ => EntryKindFilter::All,
    };
    let page_size = params.limit.unwrap_or(default_page_size).clamp(1, 500);
    let page = params.page.unwrap_or_else(|| params.offset.unwrap_or(0) / page_size);

    Ok(WebSearchFilter {
        query: params.q.clone().unwrap_or_default(),
        mode,
        case_sensitive: params.case_sensitive.unwrap_or(false),
        match_all: !params.or.unwrap_or(false),
        expand_dots: params.expand_dots.unwrap_or(true),
        kind,
        volume_id: params.volume_id,
        path_prefix: params.path_prefix.clone().filter(|value| !value.trim().is_empty()),
        extensions,
        category,
        min_size: params.min_size,
        max_size: params.max_size,
        modified_after_unix: params.modified_after,
        modified_before_unix: params.modified_before,
        sort_by: parse_sort_field(params.sort.as_deref()).unwrap_or(WebSortField::Name),
        sort_dir: parse_sort_direction(params.dir.as_deref()).unwrap_or(WebSortDirection::Asc),
        page,
        page_size,
    })
}

/// Parse a sort field query string into [`WebSortField`].
pub(super) fn parse_sort_field(raw: Option<&str>) -> Option<WebSortField> {
    match raw? {
        "name" => Some(WebSortField::Name),
        "path" => Some(WebSortField::Path),
        "size" => Some(WebSortField::Size),
        "modified" => Some(WebSortField::Modified),
        _ => None,
    }
}

/// Parse a sort direction query string into [`WebSortDirection`].
pub(super) fn parse_sort_direction(raw: Option<&str>) -> Option<WebSortDirection> {
    match raw? {
        "asc" => Some(WebSortDirection::Asc),
        "desc" => Some(WebSortDirection::Desc),
        _ => None,
    }
}

/// Convert a [`DirectorySummary`] into a [`DirectorySummaryDto`] with display path mapping.
pub(super) fn directory_summary_to_dto(state: &AppState, summary: &DirectorySummary) -> DirectorySummaryDto {
    DirectorySummaryDto {
        name: summary.name.clone(),
        full_path: summary.full_path.clone(),
        display_path: state.display_path(&summary.full_path),
        volume_id: summary.volume_id,
        size: summary.recursive_bytes,
        direct_bytes: summary.direct_bytes,
        file_count: summary.file_count,
        directory_count: summary.directory_count,
        share_bps: summary.share_bps,
    }
}

/// Convert a [`DirectoryNode`] into a [`DirectoryNodeDto`] with display path mapping.
pub(super) fn directory_node_to_dto(state: &AppState, node: DirectoryNode) -> DirectoryNodeDto {
    let display_path = state.display_path(&node.full_path);
    DirectoryNodeDto {
        name: node.name,
        full_path: node.full_path,
        display_path,
        is_directory: node.is_directory,
        size: node.size,
        direct_bytes: node.direct_bytes,
        file_count: node.file_count,
        directory_count: node.directory_count,
        modified_time: node.modified_unix,
        volume_id: node.volume_id,
        share_bps: node.share_bps,
    }
}

/// Convert a [`FileEntry`] into a [`LargestFileDto`] with display path mapping.
pub(super) fn largest_file_to_dto(state: &AppState, entry: &FileEntry) -> LargestFileDto {
    LargestFileDto {
        name: entry.name.clone(),
        full_path: entry.full_path.clone(),
        display_path: state.display_path(&entry.full_path),
        size: entry.size,
        modified_time: system_time_to_unix(entry.modified_time),
        volume_id: entry.volume_id,
    }
}

/// Convert an optional [`SystemTime`] to Unix seconds.
pub(super) fn system_time_to_unix(time: Option<SystemTime>) -> Option<i64> {
    let timestamp = time?;
    match timestamp.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok(),
        Err(error) => i64::try_from(error.duration().as_secs()).ok().map(|secs| -secs),
    }
}

//! Axum HTTP router, HTML/asset handlers, JSON API endpoints, and SSE live-status stream.

use std::convert::Infallible;
use std::time::{SystemTime, UNIX_EPOCH};

use askama::Template;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cli_tools_web::{THEME_CSS, theme_bootstrap_script};
use filefind_common::{
    CategoryBreakdown, DirectoryListQuery, DirectoryNode, DirectorySummary, DuplicateSummary, EntryKindFilter,
    ExtensionBreakdown, FileEntry, HistogramBucket, SearchMode, WebSearchFilter, WebSortDirection, WebSortField,
    classify_extension, extract_extension_lower,
};
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::actions::{FileActionReport, move_indexed_paths, reveal_indexed_path, trash_indexed_paths};
use crate::charts::{
    render_category_donut_svg, render_histogram_svg, render_top_extensions_svg, render_volume_breakdown_svg,
};
use crate::source::{DaemonAction, DaemonStatusSnapshot, DataSourceKind, VolumeOverviewRow};
use crate::state::{ApiError, AppState, api_error};

/// Service marker returned by `GET /api/health` to distinguish `filefind-web` from unrelated listeners.
pub const WEB_SERVICE_NAME: &str = "filefind-web";
/// Compiled application stylesheet embedded directly into the binary.
const APP_CSS: &str = include_str!("../assets/app.css");
/// Compiled application TypeScript bundle embedded directly into the binary.
const APP_JS: &str = include_str!("../assets/app.js");
/// `LocalStorage` key used by the shared theme toggle in the filefind web UI.
const THEME_STORAGE_KEY: &str = "filefind-web-theme";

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

/// Comparison signature determining whether a new SSE `status` event should be emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusEventSignature {
    daemon_connected: bool,
    source: DataSourceKind,
    state: String,
    is_paused: bool,
    index_generation: u64,
    pending_changes: usize,
    indexed_files: u64,
    indexed_directories: u64,
    monitored_volumes: u32,
}

/// Askama template for the main web UI shell (`GET /`).
#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate<'a> {
    csrf_token: &'a str,
    allow_mutations: bool,
    default_page_size: usize,
    theme_bootstrap_js: String,
}

/// Combined payload returned by `GET /api/overview`.
#[derive(Debug, Serialize)]
struct OverviewResponse {
    status: DaemonStatusSnapshot,
    total_files: u64,
    total_directories: u64,
    total_bytes: u64,
    generation: u64,
    volumes: Vec<VolumeOverviewRow>,
    volume_chart_svg: String,
    categories: Vec<CategoryBreakdown>,
    category_donut_svg: String,
    top_directories: Vec<DirectorySummaryDto>,
    duplicates: DuplicateSummary,
}

/// Payload returned by `GET /api/metrics/filetypes`.
#[derive(Debug, Serialize)]
struct FiletypesMetricsResponse {
    generation: u64,
    total_files: u64,
    total_bytes: u64,
    by_count: bool,
    categories: Vec<CategoryBreakdown>,
    extensions: Vec<ExtensionBreakdown>,
    extensions_chart_svg: String,
    category_donut_svg: String,
}

/// Payload returned by `GET /api/metrics/distributions`.
#[derive(Debug, Serialize)]
struct DistributionsMetricsResponse {
    generation: u64,
    total_files: u64,
    total_bytes: u64,
    by_bytes: bool,
    size_histogram: Vec<HistogramBucket>,
    age_histogram: Vec<HistogramBucket>,
    size_histogram_svg: String,
    age_histogram_svg: String,
    largest_files: Vec<LargestFileDto>,
    largest_directories: Vec<DirectorySummaryDto>,
    duplicates: DuplicateSummary,
}

/// Top directory summary DTO with mapped display path.
#[derive(Debug, Serialize)]
struct DirectorySummaryDto {
    name: String,
    full_path: String,
    display_path: String,
    volume_id: i64,
    size: u64,
    direct_bytes: u64,
    file_count: u64,
    directory_count: u64,
    share_bps: u16,
}

/// Directory node DTO with both raw indexed path and mapped display path.
#[derive(Debug, Serialize)]
struct DirectoryNodeDto {
    name: String,
    full_path: String,
    display_path: String,
    is_directory: bool,
    size: u64,
    direct_bytes: u64,
    file_count: u64,
    directory_count: u64,
    modified_time: Option<i64>,
    volume_id: i64,
    share_bps: u16,
}

/// Largest file DTO with both raw indexed path and mapped display path.
#[derive(Debug, Serialize)]
struct LargestFileDto {
    name: String,
    full_path: String,
    display_path: String,
    size: u64,
    modified_time: Option<i64>,
    volume_id: i64,
}

/// Directory explorer payload returned by `GET /api/explorer`.
#[derive(Debug, Serialize)]
struct ExplorerResponse {
    current_path: String,
    display_path: String,
    parent_path: Option<String>,
    breadcrumbs: Vec<filefind_common::BreadcrumbSegment>,
    total_size: u64,
    total_files: u64,
    total_directories: u64,
    children: Vec<DirectoryNodeDto>,
    total_children: usize,
    generation: u64,
}

/// One search result row returned by `GET /api/search`.
#[derive(Debug, Serialize)]
struct SearchResultDto {
    name: String,
    full_path: String,
    display_path: String,
    is_directory: bool,
    size: u64,
    modified_time: Option<i64>,
    volume_id: i64,
    extension: String,
    category: String,
}

/// Paginated search payload returned by `GET /api/search`.
#[derive(Debug, Serialize)]
struct SearchResponse {
    items: Vec<SearchResultDto>,
    total_matches: usize,
    total_bytes: u64,
    page: usize,
    page_size: usize,
    offset: usize,
    limit: usize,
    generation: u64,
    elapsed_ms: u64,
}

/// Generic acknowledgement returned by control endpoints (`rescan`, `pause`, `resume`, `prune`, `refresh`, `reveal`).
#[derive(Debug, Serialize)]
struct ActionMessageResponse {
    ok: bool,
    message: String,
    generation: Option<u64>,
}

/// Query parameters for `GET /api/metrics/filetypes` and `GET /api/metrics/distributions`.
#[derive(Debug, Default, Deserialize)]
struct MetricsQueryParams {
    volume_id: Option<i64>,
    metric: Option<String>,
}

/// Query parameters for `GET /api/explorer`.
#[derive(Debug, Default, Deserialize)]
struct ExplorerQueryParams {
    path: Option<String>,
    volume_id: Option<i64>,
    sort: Option<String>,
    dir: Option<String>,
    limit: Option<usize>,
}

/// Query parameters for `GET /api/search`.
#[derive(Debug, Default, Deserialize)]
struct SearchQueryParams {
    q: Option<String>,
    mode: Option<String>,
    kind: Option<String>,
    volume_id: Option<i64>,
    path_prefix: Option<String>,
    ext: Option<String>,
    category: Option<String>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    modified_after: Option<i64>,
    modified_before: Option<i64>,
    or: Option<bool>,
    case_sensitive: Option<bool>,
    expand_dots: Option<bool>,
    sort: Option<String>,
    dir: Option<String>,
    page: Option<usize>,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Request body for `POST /api/files/reveal`.
#[derive(Debug, Deserialize)]
struct RevealRequest {
    path: String,
}

/// Request body for `POST /api/files/trash`.
#[derive(Debug, Deserialize)]
struct TrashRequest {
    paths: Vec<String>,
}

/// Request body for `POST /api/files/move`.
#[derive(Debug, Deserialize)]
struct MoveRequest {
    paths: Vec<String>,
    destination_dir: String,
    #[serde(default)]
    overwrite: bool,
}

impl StatusEventSignature {
    /// Extract the change-detection signature from a [`DaemonStatusSnapshot`].
    fn from_snapshot(snapshot: &DaemonStatusSnapshot) -> Self {
        Self {
            daemon_connected: snapshot.daemon_connected,
            source: snapshot.source,
            state: snapshot.state.clone(),
            is_paused: snapshot.is_paused,
            index_generation: snapshot.index_generation,
            pending_changes: snapshot.pending_changes,
            indexed_files: snapshot.indexed_files,
            indexed_directories: snapshot.indexed_directories,
            monitored_volumes: snapshot.monitored_volumes,
        }
    }
}

/// Build the complete Axum router for the filefind web interface.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/assets/theme.css", get(theme_css_handler))
        .route("/assets/app.css", get(app_css_handler))
        .route("/assets/app.js", get(app_js_handler))
        .route("/api/health", get(health_handler))
        .route("/api/daemon/status", get(daemon_status_handler))
        .route("/api/daemon/events", get(daemon_events_handler))
        .route("/api/daemon/rescan", post(daemon_rescan_handler))
        .route("/api/daemon/pause", post(daemon_pause_handler))
        .route("/api/daemon/resume", post(daemon_resume_handler))
        .route("/api/daemon/prune", post(daemon_prune_handler))
        .route("/api/overview", get(overview_handler))
        .route("/api/metrics/filetypes", get(filetypes_metrics_handler))
        .route("/api/metrics/distributions", get(distributions_metrics_handler))
        .route("/api/explorer", get(explorer_handler))
        .route("/api/search", get(search_handler))
        .route("/api/index/refresh", post(index_refresh_handler))
        .route("/api/files/reveal", post(reveal_file_handler))
        .route("/api/files/trash", post(trash_files_handler))
        .route("/api/files/move", post(move_files_handler))
        .layer(middleware::from_fn_with_state(state.clone(), enforce_trusted_authority))
        .with_state(state)
}

/// Reject any request whose `Host` (or URI authority) or `Origin` does not match the bound server authority.
async fn enforce_trusted_authority(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let uri_authority = request.uri().authority().map(axum::http::uri::Authority::as_str);
    if let Err(error_response) = state.validate_request_authority(request.headers(), uri_authority) {
        return error_response.into_response();
    }
    next.run(request).await
}

/// Render the main HTML shell with the per-process CSRF token and theme bootstrap script.
async fn index_handler(State(state): State<AppState>) -> Result<Html<String>, (StatusCode, Json<ApiError>)> {
    let template = IndexTemplate {
        csrf_token: state.csrf_token.as_ref(),
        allow_mutations: state.allow_mutations,
        default_page_size: state.default_page_size,
        theme_bootstrap_js: theme_bootstrap_script(THEME_STORAGE_KEY),
    };
    template
        .render()
        .map(Html)
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Template error: {error}")))
}

/// Serve the shared `@cli-tools/web-theme` CSS stylesheet.
async fn theme_css_handler() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], THEME_CSS).into_response()
}

/// Serve the filefind web application CSS.
async fn app_css_handler() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS).into_response()
}

/// Serve the compiled filefind web application JavaScript bundle.
async fn app_js_handler() -> Response {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        APP_JS,
    )
        .into_response()
}

/// Lightweight health endpoint used by the CLI, daemon, and tray to inspect a running server.
async fn health_handler(State(state): State<AppState>) -> Json<WebHealthResponse> {
    let source = state.source.clone();
    let generation = tokio::task::spawn_blocking(move || source.daemon_status().index_generation)
        .await
        .unwrap_or(0);
    Json(WebHealthResponse {
        service: WEB_SERVICE_NAME.to_string(),
        status: "ok".to_string(),
        source: state.source.source_kind(),
        generation,
        allow_mutations: state.allow_mutations,
        database_id: state.source.database_identity(),
    })
}

/// Return current daemon status, index totals, and generation metadata.
async fn daemon_status_handler(
    State(state): State<AppState>,
) -> Result<Json<DaemonStatusSnapshot>, (StatusCode, Json<ApiError>)> {
    let source = state.source.clone();
    let snapshot = tokio::task::spawn_blocking(move || source.daemon_status())
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?;
    Ok(Json(snapshot))
}

/// Stream live daemon status and index generation updates over Server-Sent Events (SSE).
async fn daemon_events_handler(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (sender, receiver) = mpsc::channel::<Result<Event, Infallible>>(16);
    let source = state.source;
    let poll_interval = state.sse_poll_interval;
    let mut shutdown_rx = state.shutdown_rx;

    tokio::spawn(async move {
        let mut last_signature: Option<StatusEventSignature> = None;
        let mut interval = tokio::time::interval(poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if *shutdown_rx.borrow() || sender.is_closed() {
                break;
            }
            tokio::select! {
                biased;
                () = sender.closed() => break,
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                _ = interval.tick() => {}
            }
            if *shutdown_rx.borrow() || sender.is_closed() {
                break;
            }

            let poll_source = source.clone();
            let poll_task = tokio::task::spawn_blocking(move || poll_source.daemon_status());
            let snapshot = tokio::select! {
                biased;
                () = sender.closed() => break,
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                result = poll_task => match result {
                    Ok(snapshot) => snapshot,
                    Err(_) => break,
                }
            };

            let signature = StatusEventSignature::from_snapshot(&snapshot);
            if last_signature.as_ref() != Some(&signature) {
                last_signature = Some(signature);
                if let Ok(payload) = serde_json::to_string(&snapshot) {
                    let event = Event::default().event("status").data(payload);
                    tokio::select! {
                        biased;
                        () = sender.closed() => break,
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        sent = sender.send(Ok(event)) => {
                            if sent.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    let stream = stream::unfold(
        receiver,
        |mut rx| async move { rx.recv().await.map(|event| (event, rx)) },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Trigger a daemon rescan (`POST /api/daemon/rescan`).
async fn daemon_rescan_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    dispatch_daemon_action(&state, &headers, DaemonAction::Rescan, "Rescan requested").await
}

/// Pause daemon indexing (`POST /api/daemon/pause`).
async fn daemon_pause_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    dispatch_daemon_action(&state, &headers, DaemonAction::Pause, "Daemon paused").await
}

/// Resume daemon indexing (`POST /api/daemon/resume`).
async fn daemon_resume_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    dispatch_daemon_action(&state, &headers, DaemonAction::Resume, "Daemon resumed").await
}

/// Trigger daemon offline pruning (`POST /api/daemon/prune`).
async fn daemon_prune_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    dispatch_daemon_action(&state, &headers, DaemonAction::Prune, "Prune requested").await
}

/// Shared handler helper validating CSRF and invoking a daemon action.
async fn dispatch_daemon_action(
    state: &AppState,
    headers: &HeaderMap,
    action: DaemonAction,
    success_message: &str,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    state.validate_post_request(headers)?;
    let source = state.source.clone();
    tokio::task::spawn_blocking(move || source.daemon_action(action))
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(Json(ActionMessageResponse {
        ok: true,
        message: success_message.to_string(),
        generation: None,
    }))
}

/// Return overview KPIs, volumes, SVG charts, and top directories (`GET /api/overview`).
async fn overview_handler(
    State(state): State<AppState>,
) -> Result<Json<OverviewResponse>, (StatusCode, Json<ApiError>)> {
    let app_state = state.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<OverviewResponse> {
        let status = app_state.source.daemon_status();
        let volumes = app_state.source.volumes_with_stats()?;
        let analytics = app_state.source.analytics(None)?;
        let volume_chart_svg = render_volume_breakdown_svg(&volumes);
        let category_donut_svg = render_category_donut_svg(&analytics.categories, analytics.total_size);
        let top_directories = analytics
            .largest_directories
            .iter()
            .take(15)
            .map(|summary| directory_summary_to_dto(&app_state, summary))
            .collect();

        Ok(OverviewResponse {
            status,
            total_files: analytics.total_files,
            total_directories: analytics.total_directories,
            total_bytes: analytics.total_size,
            generation: analytics.generation,
            volumes,
            volume_chart_svg,
            categories: analytics.categories.clone(),
            category_donut_svg,
            top_directories,
            duplicates: analytics.duplicate_summary.clone(),
        })
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    Ok(Json(payload))
}

/// Return filetype category & extension breakdowns with SVG charts (`GET /api/metrics/filetypes`).
async fn filetypes_metrics_handler(
    State(state): State<AppState>,
    Query(params): Query<MetricsQueryParams>,
) -> Result<Json<FiletypesMetricsResponse>, (StatusCode, Json<ApiError>)> {
    let by_count = matches!(params.metric.as_deref(), Some("count"));
    let volume_id = params.volume_id;
    let source = state.source.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<FiletypesMetricsResponse> {
        let analytics = source.analytics(volume_id)?;
        let extensions = if by_count {
            analytics.top_extensions_by_count.clone()
        } else {
            analytics.top_extensions_by_size.clone()
        };
        let extensions_chart_svg = render_top_extensions_svg(&extensions, by_count);
        let category_donut_svg = render_category_donut_svg(&analytics.categories, analytics.total_size);
        Ok(FiletypesMetricsResponse {
            generation: analytics.generation,
            total_files: analytics.total_files,
            total_bytes: analytics.total_size,
            by_count,
            categories: analytics.categories.clone(),
            extensions,
            extensions_chart_svg,
            category_donut_svg,
        })
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    Ok(Json(payload))
}

/// Return size/age histograms, largest files, largest directories,
/// and duplicate candidates (`GET /api/metrics/distributions`).
async fn distributions_metrics_handler(
    State(state): State<AppState>,
    Query(params): Query<MetricsQueryParams>,
) -> Result<Json<DistributionsMetricsResponse>, (StatusCode, Json<ApiError>)> {
    let by_bytes = matches!(params.metric.as_deref(), Some("bytes"));
    let volume_id = params.volume_id;
    let app_state = state.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<DistributionsMetricsResponse> {
        let analytics = app_state.source.analytics(volume_id)?;
        let size_histogram_svg = render_histogram_svg(&analytics.size_buckets, by_bytes, "data-size-bucket");
        let age_histogram_svg = render_histogram_svg(&analytics.age_buckets, by_bytes, "data-age-bucket");
        let largest_files = analytics
            .largest_files
            .iter()
            .map(|entry| largest_file_to_dto(&app_state, entry))
            .collect();
        let largest_directories = analytics
            .largest_directories
            .iter()
            .map(|summary| directory_summary_to_dto(&app_state, summary))
            .collect();
        Ok(DistributionsMetricsResponse {
            generation: analytics.generation,
            total_files: analytics.total_files,
            total_bytes: analytics.total_size,
            by_bytes,
            size_histogram: analytics.size_buckets.clone(),
            age_histogram: analytics.age_buckets.clone(),
            size_histogram_svg,
            age_histogram_svg,
            largest_files,
            largest_directories,
            duplicates: analytics.duplicate_summary.clone(),
        })
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    Ok(Json(payload))
}

/// Return one directory's children with rolled-up sizes and share ratios (`GET /api/explorer`).
async fn explorer_handler(
    State(state): State<AppState>,
    Query(params): Query<ExplorerQueryParams>,
) -> Result<Json<ExplorerResponse>, (StatusCode, Json<ApiError>)> {
    let sort_by = parse_sort_field(params.sort.as_deref()).unwrap_or(WebSortField::Size);
    let sort_dir = parse_sort_direction(params.dir.as_deref()).unwrap_or(WebSortDirection::Desc);
    let query = DirectoryListQuery {
        path: params.path.filter(|value| !value.trim().is_empty()),
        volume_id: params.volume_id,
        sort_by,
        sort_dir,
        limit: params.limit.unwrap_or(300).clamp(1, 1000),
    };
    let app_state = state.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<ExplorerResponse> {
        let generation = app_state.source.daemon_status().index_generation;
        let listing = app_state.source.list_directory(&query)?;
        let current_path = listing.current_path.unwrap_or_default();
        let display_path = if current_path.is_empty() {
            "All Roots".to_string()
        } else {
            app_state.display_path(&current_path)
        };
        let children = listing
            .children
            .into_iter()
            .map(|node| directory_node_to_dto(&app_state, node))
            .collect();
        Ok(ExplorerResponse {
            current_path,
            display_path,
            parent_path: listing.parent_path,
            breadcrumbs: listing.breadcrumbs,
            total_size: listing.total_bytes,
            total_files: listing.total_files,
            total_directories: listing.total_directories,
            children,
            total_children: listing.total_children,
            generation,
        })
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    Ok(Json(payload))
}

/// Run a filtered, sorted, paginated index search (`GET /api/search`).
async fn search_handler(
    State(state): State<AppState>,
    Query(params): Query<SearchQueryParams>,
) -> Result<Json<SearchResponse>, (StatusCode, Json<ApiError>)> {
    let filter = build_search_filter(&params, state.default_page_size);
    let app_state = state.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<SearchResponse> {
        let generation = app_state.source.daemon_status().index_generation;
        let page = app_state.source.search(&filter)?;
        let items = page
            .entries
            .into_iter()
            .map(|entry| {
                let display_path = app_state.display_path(&entry.full_path);
                let extension = if entry.is_directory {
                    String::new()
                } else {
                    extract_extension_lower(&entry.name)
                };
                let category = if entry.is_directory {
                    "directory".to_string()
                } else {
                    classify_extension(&extension).as_str().to_string()
                };
                SearchResultDto {
                    name: entry.name,
                    full_path: entry.full_path,
                    display_path,
                    is_directory: entry.is_directory,
                    size: entry.size,
                    modified_time: system_time_to_unix(entry.modified_time),
                    volume_id: entry.volume_id,
                    extension,
                    category,
                }
            })
            .collect();
        let offset = page.page.saturating_mul(page.page_size);
        Ok(SearchResponse {
            items,
            total_matches: page.total_matches,
            total_bytes: page.total_matched_bytes,
            page: page.page,
            page_size: page.page_size,
            offset,
            limit: page.page_size,
            generation,
            elapsed_ms: page.duration_ms,
        })
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;

    Ok(Json(payload))
}

/// Reload or refresh the index cache and drain queued changes (`POST /api/index/refresh`).
async fn index_refresh_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    state.validate_post_request(&headers)?;
    let source = state.source.clone();
    let generation = tokio::task::spawn_blocking(move || source.refresh())
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;

    Ok(Json(ActionMessageResponse {
        ok: true,
        message: "Index refreshed".to_string(),
        generation: Some(generation),
    }))
}

/// Reveal an indexed path in the OS file manager (`POST /api/files/reveal`).
async fn reveal_file_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RevealRequest>,
) -> Result<Json<ActionMessageResponse>, (StatusCode, Json<ApiError>)> {
    state.validate_post_request(&headers)?;
    let app_state = state.clone();
    let path = request.path;
    tokio::task::spawn_blocking(move || reveal_indexed_path(&app_state, &path))
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;

    Ok(Json(ActionMessageResponse {
        ok: true,
        message: "Revealed in file manager".to_string(),
        generation: None,
    }))
}

/// Move one or more indexed paths to the OS trash (`POST /api/files/trash`).
async fn trash_files_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<TrashRequest>,
) -> Result<Json<FileActionReport>, (StatusCode, Json<ApiError>)> {
    state.validate_post_request(&headers)?;
    state.require_mutations_enabled()?;
    let app_state = state.clone();
    let report = tokio::task::spawn_blocking(move || trash_indexed_paths(&app_state, &request.paths))
        .await
        .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(Json(report))
}

/// Move one or more indexed paths into a destination directory (`POST /api/files/move`).
async fn move_files_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<MoveRequest>,
) -> Result<Json<FileActionReport>, (StatusCode, Json<ApiError>)> {
    state.validate_post_request(&headers)?;
    state.require_mutations_enabled()?;
    let app_state = state.clone();
    let report = tokio::task::spawn_blocking(move || {
        move_indexed_paths(&app_state, &request.paths, &request.destination_dir, request.overwrite)
    })
    .await
    .map_err(|error| api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Task join error: {error}")))?
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(Json(report))
}

/// Build a [`WebSearchFilter`] from URL query parameters.
fn build_search_filter(params: &SearchQueryParams, default_page_size: usize) -> WebSearchFilter {
    let extensions = params.ext.as_deref().map_or_default(|raw| {
        raw.split(',')
            .map(|part| part.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
    });

    let category = params
        .category
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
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

    WebSearchFilter {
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
    }
}

/// Parse a sort field query string into [`WebSortField`].
fn parse_sort_field(raw: Option<&str>) -> Option<WebSortField> {
    match raw? {
        "name" => Some(WebSortField::Name),
        "path" => Some(WebSortField::Path),
        "size" => Some(WebSortField::Size),
        "modified" => Some(WebSortField::Modified),
        _ => None,
    }
}

/// Parse a sort direction query string into [`WebSortDirection`].
fn parse_sort_direction(raw: Option<&str>) -> Option<WebSortDirection> {
    match raw? {
        "asc" => Some(WebSortDirection::Asc),
        "desc" => Some(WebSortDirection::Desc),
        _ => None,
    }
}

/// Convert a [`DirectorySummary`] into a [`DirectorySummaryDto`] with display path mapping.
fn directory_summary_to_dto(state: &AppState, summary: &DirectorySummary) -> DirectorySummaryDto {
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
fn directory_node_to_dto(state: &AppState, node: DirectoryNode) -> DirectoryNodeDto {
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
fn largest_file_to_dto(state: &AppState, entry: &FileEntry) -> LargestFileDto {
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
fn system_time_to_unix(time: Option<SystemTime>) -> Option<i64> {
    let timestamp = time?;
    match timestamp.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).ok(),
        Err(error) => i64::try_from(error.duration().as_secs()).ok().map(|secs| -secs),
    }
}

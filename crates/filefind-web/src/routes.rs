//! Axum HTTP router, HTML/asset handlers, and index, explorer, search, and file-action endpoints.

#![allow(clippy::unused_async, reason = "Axum handlers must return futures")]

mod daemon;
mod dto;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use askama::Template;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cli_tools_web::{THEME_CSS, theme_bootstrap_script};
use filefind_common::web_health::{WEB_SERVICE_NAME, WebHealthResponse};
use filefind_common::{
    DirectoryListQuery, WebSortDirection, WebSortField, classify_extension, extract_extension_lower,
};
use tower::ServiceBuilder;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::{DefaultMakeSpan, DefaultOnFailure, DefaultOnResponse, TraceLayer};
use tracing::Level;

use self::daemon::{
    daemon_events_handler, daemon_pause_handler, daemon_prune_handler, daemon_rescan_handler, daemon_resume_handler,
    daemon_status_handler,
};
use self::dto::{
    ActionMessageResponse, DistributionsMetricsResponse, ExplorerQueryParams, ExplorerResponse,
    FiletypesMetricsResponse, IndexTemplate, MetricsQueryParams, MoveRequest, OverviewResponse, RevealRequest,
    SearchQueryParams, SearchResponse, SearchResultDto, TrashRequest, build_search_filter, directory_node_to_dto,
    directory_summary_to_dto, largest_file_to_dto, parse_sort_direction, parse_sort_field, system_time_to_unix,
};
use crate::actions::{FileActionReport, move_indexed_paths, reveal_indexed_path, trash_indexed_paths};
use crate::charts::{render_category_donut_svg, render_histogram_svg, render_top_extensions_svg};
use crate::errors::{ApiError, JsonBody, QueryParams};
use crate::state::{AppState, CsrfGuard, MutationGuard, validate_fetch_site};

/// Header name used to correlate requests across logs and responses.
pub static REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");
/// Per-request timeout applied to standard read and control endpoints (excludes SSE and bulk file mutations).
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest accepted client-supplied `x-request-id` header value in bytes.
const MAX_REQUEST_ID_LEN: usize = 128;
/// Monotonic counter mixed into generated request IDs so concurrent calls never collide.
static REQUEST_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
/// Compiled application stylesheet embedded directly into the binary.
const APP_CSS: &str = include_str!("../assets/app.css");
/// Compiled application TypeScript bundle embedded directly into the binary.
const APP_JS: &str = include_str!("../assets/app.js");
/// Cache policy of the embedded assets, so a browser always revalidates and picks up a new build.
const ASSET_CACHE_CONTROL: &str = "no-cache";
/// Path prefix of the routes that read the index or act on it, which pages of other sites may not request.
const API_PATH_PREFIX: &str = "/api/";
/// `LocalStorage` key used by the shared theme toggle in the filefind web UI.
const THEME_STORAGE_KEY: &str = "filefind-web-theme";

/// Build the complete Axum router for the filefind web interface.
///
/// Standard read and control routes run behind a request timeout layer,
/// while long-lived SSE (`/api/daemon/events`) and potentially slow file mutations
/// (`/api/files/trash`, `/api/files/move`) bypass the short timeout.
/// Outer middleware provides debug request tracing, `x-request-id` correlation,
/// bound-authority and cross-site request enforcement, headers that forbid framing, and JSON `404`/`405` fallbacks.
pub fn build_router(state: AppState) -> Router {
    let timed_routes = Router::new()
        .route("/", get(index_handler))
        .route("/assets/theme.css", get(theme_css_handler))
        .route("/assets/app.css", get(app_css_handler))
        .route("/assets/app.js", get(app_js_handler))
        .route("/api/health", get(health_handler))
        .route("/api/daemon/status", get(daemon_status_handler))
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
        .route_layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            DEFAULT_REQUEST_TIMEOUT,
        ));

    let long_running_routes = Router::new()
        .route("/api/daemon/events", get(daemon_events_handler))
        .route("/api/files/trash", post(trash_files_handler))
        .route("/api/files/move", post(move_files_handler));

    timed_routes
        .merge(long_running_routes)
        .fallback(not_found_handler)
        .method_not_allowed_fallback(method_not_allowed_handler)
        .layer(
            ServiceBuilder::new()
                .layer(
                    TraceLayer::new_for_http()
                        .make_span_with(DefaultMakeSpan::new().level(Level::DEBUG))
                        .on_response(DefaultOnResponse::new().level(Level::DEBUG))
                        .on_failure(DefaultOnFailure::new().level(Level::WARN)),
                )
                .layer(middleware::from_fn(request_id_middleware))
                .layer(middleware::from_fn_with_state(state.clone(), enforce_trusted_authority)),
        )
        .layer(middleware::map_response(forbid_framing))
        .with_state(state)
}

/// Propagate a valid client `x-request-id` header or generate a fresh 32-character hex ID.
async fn request_id_middleware(mut request: Request, next: Next) -> Response {
    let request_id = ensure_request_id(&mut request);
    let mut response = next.run(request).await;
    response.headers_mut().insert(REQUEST_ID_HEADER.clone(), request_id);
    response
}

/// Forbid every page to show a response in a frame, where its buttons could be clicked unseen.
async fn forbid_framing(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    response
}

/// Reject any request whose `Host` (or URI authority) or `Origin` does not match the bound server authority,
/// and any API request that a page of another site makes.
async fn enforce_trusted_authority(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let uri_authority = request.uri().authority().map(axum::http::uri::Authority::as_str);
    if let Err(error_response) = state.validate_request_authority(request.headers(), uri_authority) {
        return error_response.into_response();
    }
    if request.uri().path().starts_with(API_PATH_PREFIX)
        && let Err(error_response) = validate_fetch_site(request.headers())
    {
        return error_response.into_response();
    }
    next.run(request).await
}

/// Return a JSON `404 Not Found` response without echoing the requested path.
#[axum::debug_handler]
async fn not_found_handler() -> ApiError {
    ApiError::NotFound("Path does not exist".to_string())
}

/// Return a JSON `405 Method Not Allowed` response for unsupported HTTP methods on matched routes.
#[axum::debug_handler]
async fn method_not_allowed_handler() -> ApiError {
    ApiError::MethodNotAllowed
}

/// Render the main HTML shell with the per-process CSRF token and theme bootstrap script.
#[axum::debug_handler]
async fn index_handler(State(state): State<AppState>) -> Result<Html<String>, ApiError> {
    let template = IndexTemplate {
        csrf_token: state.csrf_token.as_ref(),
        allow_mutations: state.allow_mutations,
        default_page_size: state.default_page_size,
        theme_bootstrap_js: theme_bootstrap_script(THEME_STORAGE_KEY),
    };
    template
        .render()
        .map(Html)
        .map_err(|error| ApiError::Internal(format!("Template error: {error}")))
}

/// Serve the shared `@cli-tools/web-theme` CSS stylesheet.
#[axum::debug_handler]
async fn theme_css_handler() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, ASSET_CACHE_CONTROL),
        ],
        THEME_CSS,
    )
        .into_response()
}

/// Serve the filefind web application CSS.
#[axum::debug_handler]
async fn app_css_handler() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, ASSET_CACHE_CONTROL),
        ],
        APP_CSS,
    )
        .into_response()
}

/// Serve the compiled filefind web application JavaScript bundle.
#[axum::debug_handler]
async fn app_js_handler() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, ASSET_CACHE_CONTROL),
        ],
        APP_JS,
    )
        .into_response()
}

/// Lightweight health endpoint used by the CLI, daemon, and tray to inspect a running server.
#[axum::debug_handler]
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

/// Return overview KPIs, volumes, SVG charts, and top directories (`GET /api/overview`).
#[axum::debug_handler]
async fn overview_handler(State(state): State<AppState>) -> Result<Json<OverviewResponse>, ApiError> {
    let app_state = state.clone();
    let payload = tokio::task::spawn_blocking(move || -> anyhow::Result<OverviewResponse> {
        let status = app_state.source.daemon_status();
        let volumes = app_state.source.volumes_with_stats()?;
        let analytics = app_state.source.analytics(None)?;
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
            categories: analytics.categories.clone(),
            category_donut_svg,
            top_directories,
            duplicates: analytics.duplicate_summary.clone(),
        })
    })
    .await
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::Internal(error.to_string()))?;

    Ok(Json(payload))
}

/// Return filetype category & extension breakdowns with SVG charts (`GET /api/metrics/filetypes`).
#[axum::debug_handler]
async fn filetypes_metrics_handler(
    State(state): State<AppState>,
    QueryParams(params): QueryParams<MetricsQueryParams>,
) -> Result<Json<FiletypesMetricsResponse>, ApiError> {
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
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::Internal(error.to_string()))?;

    Ok(Json(payload))
}

/// Return size/age histograms, largest files, largest directories,
/// and duplicate candidates (`GET /api/metrics/distributions`).
#[axum::debug_handler]
async fn distributions_metrics_handler(
    State(state): State<AppState>,
    QueryParams(params): QueryParams<MetricsQueryParams>,
) -> Result<Json<DistributionsMetricsResponse>, ApiError> {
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
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::Internal(error.to_string()))?;

    Ok(Json(payload))
}

/// Return one directory's children with rolled-up sizes and share ratios (`GET /api/explorer`).
#[axum::debug_handler]
async fn explorer_handler(
    State(state): State<AppState>,
    QueryParams(params): QueryParams<ExplorerQueryParams>,
) -> Result<Json<ExplorerResponse>, ApiError> {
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
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::Internal(error.to_string()))?;

    Ok(Json(payload))
}

/// Run a filtered, sorted, paginated index search (`GET /api/search`).
#[axum::debug_handler]
async fn search_handler(
    State(state): State<AppState>,
    QueryParams(params): QueryParams<SearchQueryParams>,
) -> Result<Json<SearchResponse>, ApiError> {
    let filter = build_search_filter(&params, state.default_page_size)?;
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
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::BadRequest(error.to_string()))?;

    Ok(Json(payload))
}

/// Reload or refresh the index cache and drain queued changes (`POST /api/index/refresh`).
#[axum::debug_handler]
async fn index_refresh_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    let source = state.source.clone();
    let generation = tokio::task::spawn_blocking(move || source.refresh())
        .await
        .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
        .map_err(|error| ApiError::Internal(error.to_string()))?;

    Ok(Json(ActionMessageResponse {
        ok: true,
        message: "Index refreshed".to_string(),
        generation: Some(generation),
    }))
}

/// Reveal an indexed path in the OS file manager (`POST /api/files/reveal`).
#[axum::debug_handler]
async fn reveal_file_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
    JsonBody(request): JsonBody<RevealRequest>,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    let app_state = state.clone();
    let path = request.path;
    tokio::task::spawn_blocking(move || reveal_indexed_path(&app_state, &path))
        .await
        .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;

    Ok(Json(ActionMessageResponse {
        ok: true,
        message: "Revealed in file manager".to_string(),
        generation: None,
    }))
}

/// Move one or more indexed paths to the OS trash (`POST /api/files/trash`).
#[axum::debug_handler]
async fn trash_files_handler(
    State(state): State<AppState>,
    _mutations: MutationGuard,
    JsonBody(request): JsonBody<TrashRequest>,
) -> Result<Json<FileActionReport>, ApiError> {
    let app_state = state.clone();
    let report = tokio::task::spawn_blocking(move || trash_indexed_paths(&app_state, &request.paths))
        .await
        .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok(Json(report))
}

/// Move one or more indexed paths into a destination directory (`POST /api/files/move`).
#[axum::debug_handler]
async fn move_files_handler(
    State(state): State<AppState>,
    _mutations: MutationGuard,
    JsonBody(request): JsonBody<MoveRequest>,
) -> Result<Json<FileActionReport>, ApiError> {
    let app_state = state.clone();
    let report = tokio::task::spawn_blocking(move || {
        move_indexed_paths(&app_state, &request.paths, &request.destination_dir, request.overwrite)
    })
    .await
    .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
    .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok(Json(report))
}

/// Return a valid client-supplied `x-request-id` header or generate and insert a fresh 32-char hex ID.
fn ensure_request_id(request: &mut Request) -> HeaderValue {
    if let Some(existing) = request.headers().get(&REQUEST_ID_HEADER)
        && let Ok(text) = existing.to_str()
        && !text.is_empty()
        && text.len() <= MAX_REQUEST_ID_LEN
        && text.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
    {
        return existing.clone();
    }

    let generated = generate_request_id();
    request
        .headers_mut()
        .insert(REQUEST_ID_HEADER.clone(), generated.clone());
    generated
}

/// Generate a 32-character lowercase hex request ID derived from wall-clock time, PID, and a monotonic counter.
fn generate_request_id() -> HeaderValue {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |duration| duration.as_nanos());
    let pid = std::process::id();
    let sequence = REQUEST_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = blake3::Hasher::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&sequence.to_le_bytes());
    let hex = hasher.finalize().to_hex();
    let short_hex = hex.as_str().get(..32).unwrap_or(hex.as_str());
    HeaderValue::from_str(short_hex).unwrap_or_else(|_| HeaderValue::from_static("unknown"))
}

#[cfg(test)]
mod test_request_id {
    use axum::body::Body;

    use super::*;

    #[test]
    fn generated_request_ids_are_32_hex_chars_and_unique() {
        let first = generate_request_id();
        let second = generate_request_id();
        assert_eq!(first.len(), 32);
        assert!(first.to_str().unwrap().chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn ensure_request_id_keeps_valid_ids_and_replaces_blank_or_oversized_values() {
        let mut valid = Request::builder()
            .header(&REQUEST_ID_HEADER, "client-id-123")
            .body(Body::empty())
            .unwrap();
        assert_eq!(ensure_request_id(&mut valid), "client-id-123");

        let mut blank = Request::builder()
            .header(&REQUEST_ID_HEADER, "   ")
            .body(Body::empty())
            .unwrap();
        let blank_id = ensure_request_id(&mut blank);
        assert_eq!(blank_id.len(), 32);
        assert_eq!(blank.headers()[&REQUEST_ID_HEADER], blank_id);

        let mut oversized = Request::builder()
            .header(&REQUEST_ID_HEADER, "x".repeat(MAX_REQUEST_ID_LEN + 1))
            .body(Body::empty())
            .unwrap();
        let oversized_id = ensure_request_id(&mut oversized);
        assert_eq!(oversized_id.len(), 32);
        assert_eq!(oversized.headers()[&REQUEST_ID_HEADER], oversized_id);
    }
}

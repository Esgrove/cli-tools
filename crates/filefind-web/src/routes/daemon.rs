//! Daemon status, Server-Sent Events (SSE) live stream, and control action handlers.

#![allow(clippy::unused_async, reason = "Axum handlers must return futures")]

use std::convert::Infallible;

use axum::Json;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use filefind_common::web_health::DataSourceKind;
use futures::stream::{self, Stream};
use tokio::sync::mpsc;

use super::dto::ActionMessageResponse;
use crate::errors::ApiError;
use crate::source::{DaemonAction, DaemonStatusSnapshot};
use crate::state::{AppState, CsrfGuard};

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

/// Return current daemon status, index totals, and generation metadata.
#[axum::debug_handler]
pub(super) async fn daemon_status_handler(
    State(state): State<AppState>,
) -> Result<Json<DaemonStatusSnapshot>, ApiError> {
    let source = state.source.clone();
    let snapshot = tokio::task::spawn_blocking(move || source.daemon_status())
        .await
        .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?;
    Ok(Json(snapshot))
}

/// Stream live daemon status and index generation updates over Server-Sent Events (SSE).
#[axum::debug_handler]
pub(super) async fn daemon_events_handler(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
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
#[axum::debug_handler]
pub(super) async fn daemon_rescan_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    dispatch_daemon_action(&state, DaemonAction::Rescan, "Rescan requested").await
}

/// Pause daemon indexing (`POST /api/daemon/pause`).
#[axum::debug_handler]
pub(super) async fn daemon_pause_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    dispatch_daemon_action(&state, DaemonAction::Pause, "Daemon paused").await
}

/// Resume daemon indexing (`POST /api/daemon/resume`).
#[axum::debug_handler]
pub(super) async fn daemon_resume_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    dispatch_daemon_action(&state, DaemonAction::Resume, "Daemon resumed").await
}

/// Trigger daemon offline pruning (`POST /api/daemon/prune`).
#[axum::debug_handler]
pub(super) async fn daemon_prune_handler(
    State(state): State<AppState>,
    _csrf: CsrfGuard,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    dispatch_daemon_action(&state, DaemonAction::Prune, "Prune requested").await
}

/// Shared handler helper invoking a daemon action after CSRF validation.
async fn dispatch_daemon_action(
    state: &AppState,
    action: DaemonAction,
    success_message: &str,
) -> Result<Json<ActionMessageResponse>, ApiError> {
    let source = state.source.clone();
    tokio::task::spawn_blocking(move || source.daemon_action(action))
        .await
        .map_err(|error| ApiError::Internal(format!("Task join error: {error}")))?
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok(Json(ActionMessageResponse {
        ok: true,
        message: success_message.to_string(),
        generation: None,
    }))
}

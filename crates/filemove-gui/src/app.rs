//! The main window: the state behind the job list.

use cli_tools_filemove::JobQueue;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};

use crate::job_row::{JobRow, update_rows};
use crate::session::{QueueUpdate, Session, watch};
use crate::theme::{color, follow_system, palette};

/// Name of the app in its window title.
pub const APP_TITLE: &str = "Filemove";

/// The content of the main window.
pub struct AppView {
    /// The queue that this process owns, which answers other processes while the window is open.
    _session: Session,
    /// One row per job, in the order of the queue.
    pub(crate) rows: Vec<JobRow>,
    /// Keep the view informed about the system.
    _subscriptions: Vec<Subscription>,
}

/// What the window shows when the queue cannot be opened.
///
/// A queue without its journal would forget its jobs, so there is none in that case.
pub struct StartError {
    /// What went wrong.
    message: String,
    /// Keeps the view informed about the system.
    _subscription: Subscription,
}

impl AppView {
    /// Create the content of the main window, which follows the queue from now on.
    pub fn new(session: Session, window: &mut Window, cx: &Context<Self>) -> Self {
        Self::follow_queue(session.queue.clone(), cx);
        Self::follow_show_requests(&session, window, cx);
        Self {
            _session: session,
            rows: Vec::new(),
            _subscriptions: vec![follow_system(window, cx)],
        }
    }

    /// Take over the state of the queue.
    fn update(&mut self, update: QueueUpdate, cx: &mut Context<Self>) {
        update_rows(&mut self.rows, update.jobs, update.time);
        cx.notify();
    }

    /// Show the updates of the queue.
    fn follow_queue(queue: JobQueue, cx: &Context<Self>) {
        let updates = watch(queue);
        cx.spawn(async move |view, cx| {
            while let Ok(update) = updates.recv().await {
                if view.update(cx, |view, cx| view.update(update, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Come to the front when another process asks for the window.
    fn follow_show_requests(session: &Session, window: &Window, cx: &Context<Self>) {
        let requests = session.show_requests.clone();
        cx.spawn_in(window, async move |_, cx| {
            while requests.recv().await.is_ok() {
                if cx.update(|window, _| window.activate_window()).is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = palette(cx);
        let content = div()
            .size_full()
            .bg(color(palette.background))
            .text_color(color(palette.foreground));
        if self.rows.is_empty() {
            return content
                .flex()
                .items_center()
                .justify_center()
                .text_color(color(palette.muted_foreground))
                .child("No transfers")
                .into_any_element();
        }
        content
            .child(
                div()
                    .id("job-list")
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .overflow_y_scroll()
                    .children(self.rows.iter().map(|row| Self::render_row(row, cx))),
            )
            .into_any_element()
    }
}

impl StartError {
    /// Create the message for an error.
    pub fn new(error: &anyhow::Error, window: &mut Window, cx: &Context<Self>) -> Self {
        Self {
            message: format!("{error:#}"),
            _subscription: follow_system(window, cx),
        }
    }
}

impl Render for StartError {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = palette(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .bg(color(palette.background))
            .text_color(color(palette.foreground))
            .child("The transfer queue could not be opened")
            .child(
                div()
                    .text_color(color(palette.danger))
                    .child(SharedString::from(self.message.clone())),
            )
    }
}

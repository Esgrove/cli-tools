//! The main window: the state behind the job list.

use std::time::Instant;

use anyhow::Result;
use cli_tools_filemove::{JobCommand, JobId, JobQueue};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};

use crate::file_table::FileTable;
use crate::job_row::{JobRow, update_rows};
use crate::overall::OverallProgress;
use crate::session::{QueueUpdate, Session, watch};
use crate::taskbar::TaskbarButton;
use crate::theme::{color, follow_system, palette};

/// Name of the app in its window title.
pub const APP_TITLE: &str = "Filemove";

/// The content of the main window.
pub struct AppView {
    /// The queue that this process owns, which answers other processes while the window is open.
    session: Session,
    /// One row per job, in the order of the queue.
    pub(crate) rows: Vec<JobRow>,
    /// The open file list.
    pub(crate) file_table: Option<FileTable>,
    /// Whether the answer to a question counts for all files of its job.
    pub(crate) apply_to_all: bool,
    /// The taskbar button of the window.
    taskbar: TaskbarButton,
    /// Why the latest command was refused.
    error: Option<SharedString>,
    /// When the rows were last read. Updates from before that are out of date.
    updated: Instant,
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
        Self::follow_queue(session.queue.clone(), window, cx);
        Self::follow_show_requests(&session, window, cx);
        Self {
            session,
            rows: Vec::new(),
            file_table: None,
            apply_to_all: false,
            taskbar: TaskbarButton::new(window),
            error: None,
            updated: Instant::now(),
            _subscriptions: vec![follow_system(window, cx)],
        }
    }

    /// Change a job, and show the result at once.
    pub(crate) fn run_command(&mut self, id: JobId, command: JobCommand, cx: &mut Context<Self>) {
        let result = self.session.queue.command(id, command);
        self.show_result(result, cx);
    }

    /// Submit the failed files of a job as a new job.
    pub(crate) fn retry_failed(&mut self, id: JobId, cx: &mut Context<Self>) {
        let result = self.session.queue.retry_failed(id).map(drop);
        self.show_result(result, cx);
    }

    /// Open the file list of a job, or close it.
    pub(crate) fn toggle_files(&mut self, id: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let is_open = self.file_table.as_ref().is_some_and(|table| table.job == id);
        self.file_table = (!is_open).then(|| {
            let table = FileTable::new(id, self.session.queue.clone(), window, cx);
            table.plan(cx);
            table
        });
        self.follow_files(cx);
        cx.notify();
    }

    /// Take over the state of the queue.
    fn update(&mut self, update: QueueUpdate, cx: &mut Context<Self>) {
        if update.time < self.updated {
            return;
        }
        self.updated = update.time;
        update_rows(&mut self.rows, update.jobs, update.time);
        self.follow_files(cx);
        cx.notify();
    }

    /// Show the progress of all jobs in the title bar and on the taskbar button.
    ///
    /// This does not belong to drawing, since a minimized window is not drawn.
    fn show_overall_progress(&mut self, window: &mut Window) {
        let progress = OverallProgress::of(&self.rows);
        if self.taskbar.show(progress) {
            window.set_window_title(&progress.title());
        }
    }

    /// Bring the open file list up to date, and close it when its job is gone.
    fn follow_files(&mut self, cx: &mut Context<Self>) {
        let Some(table) = &self.file_table else {
            return;
        };
        match self.rows.iter().find(|row| row.id() == table.job) {
            None => self.file_table = None,
            Some(row) if row.can_move() => {}
            Some(_) => table.follow(cx),
        }
    }

    /// Show what a command did, or why it was refused.
    fn show_result(&mut self, result: Result<()>, cx: &mut Context<Self>) {
        self.error = result.err().map(|error| format!("{error:#}").into());
        let time = Instant::now();
        self.update(
            QueueUpdate {
                jobs: self.session.queue.jobs(),
                time,
            },
            cx,
        );
    }

    /// Show the updates of the queue.
    fn follow_queue(queue: JobQueue, window: &Window, cx: &Context<Self>) {
        let updates = watch(queue);
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(update) = updates.recv().await {
                let shown = view.update_in(cx, |view, window, cx| {
                    view.update(update, cx);
                    view.show_overall_progress(window);
                });
                if shown.is_err() {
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
            .flex()
            .flex_col()
            .child(
                div()
                    .id("job-list")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .overflow_y_scroll()
                    .children(self.rows.iter().map(|row| self.render_row(row, cx))),
            )
            .children(self.error.clone().map(|error| {
                div()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .text_color(color(palette.danger))
                    .child(error)
            }))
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

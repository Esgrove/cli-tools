//! The main window: the state behind the job list.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
#[cfg(windows)]
use cli_tools_filemove::clipboard::ClipboardFiles;
use cli_tools_filemove::{JobCommand, JobId, JobQueue, WindowRequest};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyWindowHandle, Context, Div, ExternalPaths, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div,
};

use crate::all_jobs::MainMenu;
use crate::attention::Attention;
use crate::closing::WindowActions;
use crate::control_ids::{DISMISS_ERROR, EMPTY_HINT, ERROR_LINE, JOB_ROW, MAIN_MENU, SETTINGS, of_job};
use crate::file_table::FileTable;
use crate::job_row::{JobRow, update_rows};
use crate::overall::OverallProgress;
use crate::session::{QueueUpdate, Session, watch};
use crate::settings_window;
use crate::taskbar::TaskbarButton;
use crate::text_tooltip::whole_text;
use crate::theme::{color, follow_system, palette};

/// Name of the app in its window title.
pub const APP_TITLE: &str = "Filemove";

/// How files get into the window, shown while it is empty.
const ADD_FILES_HINT: &str = if cfg!(windows) {
    "Drop files here, or copy or cut them and press Ctrl+V"
} else {
    "Drop files here"
};

/// The content of the main window.
pub struct AppView {
    /// The queue that this process owns, which answers other processes while the window is open.
    pub(crate) session: Session,
    /// Minimizes, quits, and shows files.
    pub(crate) actions: WindowActions,
    /// Files that were chosen in Explorer and have no target yet.
    pub(crate) selection: Vec<PathBuf>,
    /// The cut files among them, which leave the clipboard once they are moved.
    #[cfg(windows)]
    pub(crate) cut_files: Option<ClipboardFiles>,
    /// Whether the app quits after the files in flight.
    pub(crate) is_finishing: bool,
    /// One row per job, in the order of the queue.
    pub(crate) rows: Vec<JobRow>,
    /// The open file list.
    pub(crate) file_table: Option<FileTable>,
    /// The jobs whose open question is answered for all of their files.
    pub(crate) apply_to_all: HashSet<JobId>,
    /// The settings window, which may be closed by now.
    pub(crate) settings_window: Option<AnyWindowHandle>,
    /// The taskbar button of the window.
    taskbar: TaskbarButton,
    /// What the user was called for already.
    attention: Attention,
    /// Why the last command that failed was refused, until the user dismisses it.
    pub(crate) error: Option<SharedString>,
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
    pub fn new(session: Session, actions: WindowActions, window: &mut Window, cx: &Context<Self>) -> Self {
        Self::follow_queue(session.queue.clone(), window, cx);
        Self::follow_window_requests(&session, window, cx);
        Self {
            session,
            actions,
            selection: Vec::new(),
            #[cfg(windows)]
            cut_files: None,
            is_finishing: false,
            rows: Vec::new(),
            file_table: None,
            apply_to_all: HashSet::new(),
            settings_window: None,
            taskbar: TaskbarButton::new(window),
            attention: Attention::default(),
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

    /// Open the settings, or bring their window to the front.
    pub(crate) fn open_settings(&self, cx: &mut Context<Self>) {
        let shown = self
            .settings_window
            .map(|window| window.update(cx, |_, window, _| window.activate_window()));
        if matches!(shown, Some(Ok(()))) {
            return;
        }
        let opening = settings_window::open(self.session.settings.clone(), cx);
        cx.spawn(async move |view, cx| {
            let opened = opening.await;
            // The view is gone only when the app ends.
            let _ = view.update(cx, |view, cx| {
                match opened {
                    Ok(window) => view.settings_window = Some(window),
                    Err(error) => view.error = Some(format!("The settings cannot be opened: {error:#}").into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show what a command did, or why it was refused. A command that succeeds keeps the error of an earlier one.
    pub(crate) fn show_result(&mut self, result: Result<()>, cx: &mut Context<Self>) {
        if let Err(error) = result {
            self.error = Some(format!("{error:#}").into());
        }
        let time = Instant::now();
        self.update(
            QueueUpdate {
                jobs: self.session.queue.jobs(),
                time,
            },
            cx,
        );
    }

    /// Take over the state of the queue.
    fn update(&mut self, update: QueueUpdate, cx: &mut Context<Self>) {
        if update.time < self.updated {
            return;
        }
        self.updated = update.time;
        update_rows(&mut self.rows, update.jobs, update.time);
        self.forget_answered();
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

    /// Flash the taskbar button when a job needs the user, who does not look at the window.
    fn call_for_attention(&mut self, window: &Window) {
        if self.attention.is_needed(&self.rows) && !window.is_window_active() {
            #[cfg(windows)]
            self.taskbar.flash();
        }
    }

    /// The line at the bottom with the latest problem and the settings.
    fn render_bar(&self, cx: &Context<Self>) -> Div {
        let (entries, view) = (MainMenu::new(&self.rows), cx.weak_entity());
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_2()
            .pb_1()
            .text_sm()
            .child(div().flex().flex_1().min_w_0().items_center().gap_1().px_1().when_some(
                self.error.clone(),
                |line, error| {
                    line.child(
                        div()
                            .id(ERROR_LINE)
                            .aria_label(error.clone())
                            .test_support()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette(cx).danger))
                            .tooltip(whole_text(error.clone()))
                            .child(error),
                    )
                    .child(
                        Button::new(DISMISS_ERROR)
                            .icon(IconName::Close)
                            .tooltip("Dismiss")
                            .accessibility_label("Dismiss the message")
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.error = None;
                                cx.notify();
                            })),
                    )
                },
            ))
            .child(
                Button::new(SETTINGS)
                    .icon(IconName::Settings)
                    .tooltip("Settings")
                    .accessibility_label("Settings")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|view, _, _, cx| view.open_settings(cx))),
            )
            .child(
                Button::new(MAIN_MENU)
                    .icon(IconName::Menu)
                    .tooltip("Menu")
                    .accessibility_label("Menu")
                    .ghost()
                    .small()
                    .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| entries.fill(menu, &view)),
            )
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

    /// Show the updates of the queue.
    fn follow_queue(queue: JobQueue, window: &Window, cx: &Context<Self>) {
        let updates = watch(queue);
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(update) = updates.recv().await {
                let shown = view.update_in(cx, |view, window, cx| {
                    view.update(update, cx);
                    view.show_overall_progress(window);
                    view.call_for_attention(window);
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Come to the front and take the chosen files when another process asks for it.
    fn follow_window_requests(session: &Session, window: &Window, cx: &Context<Self>) {
        let requests = session.window_requests.clone();
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(request) = requests.recv().await {
                let shown = view.update_in(cx, |view, window, cx| {
                    window.activate_window();
                    if let WindowRequest::Select(paths) = request {
                        view.select(paths, cx);
                    }
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = palette(cx);
        let content = div()
            .size_full()
            .bg(color(palette.background))
            .text_color(color(palette.foreground));
        if self.is_finishing {
            return content.child(self.render_finishing(cx));
        }
        let list = div().id("job-list").flex_1().min_h_0().flex();
        let list = if self.rows.is_empty() {
            list.flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_color(color(palette.muted_foreground))
                .child("No transfers")
                .child(
                    div()
                        .id(EMPTY_HINT)
                        .aria_label(ADD_FILES_HINT)
                        .test_support()
                        .text_sm()
                        .child(ADD_FILES_HINT),
                )
        } else {
            list.flex_col()
                .gap_1()
                .p_2()
                .overflow_y_scroll()
                .children(self.rows.iter().map(|row| {
                    let focus = window.use_keyed_state(of_job(JOB_ROW, row.id()), cx, |_, cx| cx.focus_handle());
                    let focus = focus.read(cx).clone();
                    self.render_row(row, &focus, cx)
                }))
        };
        let selection = (!self.selection.is_empty()).then(|| self.render_selection(cx));
        let hovered = cx.theme().colors.list_hover;
        content
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(hovered))
            .on_drop(cx.listener(|view, files: &ExternalPaths, _, cx| view.select(files.paths().to_vec(), cx)))
            .flex()
            .flex_col()
            .children(selection)
            .child(list)
            .child(self.render_bar(cx))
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

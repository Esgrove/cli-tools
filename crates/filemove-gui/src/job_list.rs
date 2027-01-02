//! Drawing the rows of the job list.

use cli_tools_filemove::{JobMessageKind, JobState, Operation};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, FocusHandle, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Role, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, div, px,
};

use crate::app::AppView;
use crate::control_ids::{HANDLE, JOB_ROW, of_job};
use crate::job_order::{DraggedJob, RowMenu, fill_row_menu};
use crate::job_row::JobRow;
use crate::speed_graph::speed_graph;
use crate::theme::{color, palette};

/// Width of the numbers on the right.
const NUMBERS_WIDTH: Pixels = px(230.0);

/// Width of the job number.
const JOB_NUMBER_WIDTH: Pixels = px(28.0);

impl AppView {
    /// One job with its paths, its state, and its numbers.
    pub(crate) fn render_row(&self, row: &JobRow, focus: &FocusHandle, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let hovered = theme.colors.list_hover;
        let id = row.id();
        let (entries, view) = (RowMenu::from(row), cx.weak_entity());
        let row_focus = focus.clone();
        div()
            .id(of_job(JOB_ROW, id))
            .role(Role::ListItem)
            .aria_label(row_label(row))
            .track_focus(focus)
            .tab_index(0)
            .on_key_down(cx.listener(move |view, event, window, cx| {
                // The keys of a focused button or table in the row bubble up to here.
                if row_focus.is_focused(window) {
                    view.on_focused_row_key(id, event, window, cx);
                }
                view.on_row_key(id, event, cx);
            }))
            .drag_over::<DraggedJob>(move |style, _, _, _| style.bg(hovered))
            .on_drop(cx.listener(move |view, dragged: &DraggedJob, _, cx| view.drop_job(dragged.id, id, cx)))
            .test_support()
            .flex_none()
            .w_full()
            .overflow_hidden()
            .rounded(theme.radius)
            .bg(theme.colors.list)
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .child(speed_graph(row, cx))
                    .child(self.render_files_button(id, cx))
                    .child(render_number(row, cx))
                    .child(render_paths(row, cx))
                    .child(render_numbers(row, cx))
                    .child(Self::render_controls(row, cx)),
            )
            .children(
                row.status
                    .conflict
                    .as_ref()
                    .map(|conflict| self.render_conflict(id, conflict, cx)),
            )
            .children(
                self.file_table
                    .as_ref()
                    .filter(|table| table.job == id)
                    .map(|table| table.render(cx)),
            )
            .context_menu(move |menu, _, _| fill_row_menu(menu, entries, &view))
    }
}

/// The number of the job below the icon of its operation. A waiting job is dragged by it.
fn render_number(row: &JobRow, cx: &App) -> impl IntoElement + use<> {
    let icon = match row.status.operation {
        Operation::Copy => IconName::Copy,
        Operation::Move => IconName::ArrowRight,
    };
    let number = div()
        .id(of_job(HANDLE, row.id()))
        .test_support()
        .flex()
        .flex_col()
        .flex_none()
        .items_center()
        .gap_1()
        .w(JOB_NUMBER_WIDTH)
        .text_color(cx.theme().muted_foreground);
    let number = if row.can_move() {
        number
            .cursor_grab()
            .on_drag(DraggedJob::new(row), |dragged, _, _, cx| cx.new(|_| dragged.clone()))
    } else {
        number
    };
    number
        .child(Icon::new(icon).small())
        .child(div().text_xs().child(row.id().to_string()))
}

/// The sources, the target, and what the job does.
fn render_paths(row: &JobRow, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    let current = row
        .status
        .progress
        .current
        .as_ref()
        .filter(|_| !row.status.state.is_final())
        .and_then(|path| path.file_name())
        .map(|name| SharedString::from(name.to_string_lossy().into_owned()));
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .child(path_line().child(row.status.describe_sources()))
        .child(
            path_line()
                .text_sm()
                .text_color(muted)
                .child(row.status.target.display().to_string()),
        )
        .child(
            div()
                .flex()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .text_color(state_color(row, cx))
                        .child(row.state_text()),
                )
                .when_some(current, |line, name| {
                    line.child(div().truncate().text_color(muted).child(name))
                }),
        )
        .when_some(row.status.message.clone(), |paths, message| {
            let palette = palette(cx);
            let message_color = color(match message.kind {
                JobMessageKind::Warning => palette.warning,
                JobMessageKind::Error => palette.danger,
            });
            paths.child(div().text_sm().text_color(message_color).child(message.text))
        })
}

/// A line for a path that loses its start when it is too long, since the names are at the end.
fn path_line() -> Div {
    div().overflow_hidden().whitespace_nowrap().text_ellipsis_start()
}

/// The rate, the bytes, and the files, one below the other.
fn render_numbers(row: &JobRow, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    div()
        .flex()
        .flex_col()
        .flex_none()
        .items_end()
        .w(NUMBERS_WIDTH)
        .child(row.rate_text())
        .child(div().text_sm().text_color(muted).child(row.bytes_text()))
        .child(div().text_sm().text_color(muted).child(row.files_text()))
}

/// The color of the state of a job.
fn state_color(row: &JobRow, cx: &App) -> Hsla {
    let palette = palette(cx);
    color(match row.status.state {
        _ if row.status.conflict.is_some() || row.status.progress.files_failed > 0 => palette.warning,
        JobState::Waiting => palette.muted_foreground,
        JobState::Running => palette.accent,
        JobState::Finished => palette.positive,
        JobState::Paused | JobState::Cancelled => palette.warning,
        JobState::Failed => palette.danger,
    })
}

/// The whole row as one text for screen readers.
fn row_label(row: &JobRow) -> String {
    [
        format!("Job {}, {}", row.id(), row.state_text()),
        format!("{} to {}", row.status.describe_sources(), row.status.target.display()),
        row.rate_text(),
        row.bytes_text(),
        row.files_text(),
    ]
    .into_iter()
    .filter(|text| !text.is_empty())
    .collect::<Vec<_>>()
    .join(". ")
}

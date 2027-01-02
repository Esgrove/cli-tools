//! The controls of a job: its buttons and its options.

use cli_tools_filemove::{JobCommand, JobId, TransferOptions};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{Anchor, Context, Div, ParentElement as _, Styled as _, div};

use crate::app::AppView;
use crate::choices::{CONFLICT_POLICIES, UNATTENDED_LABEL, VERIFY_MODES, dropdown};
use crate::control_ids::{CONFLICT, FILES, MENU, PAUSE, REMOVE, RESUME, RETRY, STOP, UNATTENDED, VERIFY, of_job};
use crate::job_order::{RowMenu, fill_row_menu};
use crate::job_row::JobRow;

impl AppView {
    /// The button that opens the file list of a job.
    pub(crate) fn render_files_button(&self, id: JobId, cx: &Context<Self>) -> Button {
        let is_open = self.file_table.as_ref().is_some_and(|table| table.job == id);
        let (icon, tooltip) = if is_open {
            (IconName::ChevronDown, "Hide the files")
        } else {
            (IconName::ChevronRight, "Show the files")
        };
        icon_button(FILES, id, icon, tooltip)
            .on_click(cx.listener(move |view, _, window, cx| view.toggle_files(id, window, cx)))
    }

    /// The buttons and the options of a job.
    pub(crate) fn render_controls(row: &JobRow, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_none()
            .items_end()
            .gap_1()
            .child(Self::render_buttons(row, cx))
            .when(!row.status.state.is_final(), |controls| {
                controls.child(Self::render_options(row, cx))
            })
    }

    /// Change the options that a job has by now, since an open menu outlives the drawn row.
    fn change_options(&mut self, id: JobId, change: impl FnOnce(&mut TransferOptions), cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter().find(|row| row.id() == id) {
            let mut options = row.status.options;
            change(&mut options);
            self.run_command(id, JobCommand::SetOptions(options), cx);
        }
    }

    /// The buttons that fit the state of the job.
    fn render_buttons(row: &JobRow, cx: &Context<Self>) -> Div {
        let id = row.id();
        let (entries, view) = (RowMenu::from(row), cx.weak_entity());
        let command = |control, icon, tooltip, command: JobCommand| {
            icon_button(control, id, icon, tooltip)
                .on_click(cx.listener(move |view, _, _, cx| view.run_command(id, command.clone(), cx)))
        };
        div()
            .flex()
            .gap_1()
            .when(row.can_retry(), |buttons| {
                buttons.child(
                    icon_button(RETRY, id, IconName::RefreshCw, "Try the failed files again")
                        .on_click(cx.listener(move |view, _, _, cx| view.retry_failed(id, cx))),
                )
            })
            .when(row.can_pause(), |buttons| {
                buttons.child(command(PAUSE, IconName::Pause, "Pause", JobCommand::Pause))
            })
            .when(row.can_resume(), |buttons| {
                buttons.child(command(RESUME, IconName::Play, "Continue", JobCommand::Resume))
            })
            .child(if row.status.state.is_final() {
                icon_button(REMOVE, id, IconName::Close, "Remove from the list")
                    .on_click(cx.listener(move |view, _, window, cx| view.request_removal(id, window, cx)))
            } else {
                command(STOP, IconName::Square, "Stop", JobCommand::Cancel)
            })
            .child(
                icon_button(MENU, id, IconName::EllipsisVertical, "More")
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| fill_row_menu(menu, entries, &view)),
            )
    }

    /// The options that can be changed while the job waits or runs.
    fn render_options(row: &JobRow, cx: &Context<Self>) -> Div {
        let id = row.id();
        let options = row.status.options;
        let button =
            |control, tooltip: &'static str| Button::new(of_job(control, id)).tooltip(tooltip).ghost().xsmall();
        div()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .text_xs()
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(dropdown(
                        button(VERIFY, "What happens after each file"),
                        &VERIFY_MODES,
                        options.verify,
                        cx,
                        move |view, mode, cx| view.change_options(id, |options| options.verify = mode, cx),
                    ))
                    .child(dropdown(
                        button(CONFLICT, "What happens when a file exists"),
                        &CONFLICT_POLICIES,
                        options.conflict,
                        cx,
                        move |view, policy, cx| view.change_options(id, |options| options.conflict = policy, cx),
                    )),
            )
            .child(
                Checkbox::new(of_job(UNATTENDED, id))
                    .label("Unattended")
                    .tooltip(UNATTENDED_LABEL)
                    .checked(options.unattended)
                    .xsmall()
                    .on_change(cx.listener(move |view, is_on: &bool, _, cx| {
                        let is_on = *is_on;
                        view.change_options(id, |options| options.unattended = is_on, cx);
                    })),
            )
    }
}

/// A small button of a job that shows only an icon.
fn icon_button(control: &'static str, id: JobId, icon: IconName, tooltip: &'static str) -> Button {
    Button::new(of_job(control, id))
        .icon(icon)
        .tooltip(tooltip)
        .accessibility_label(tooltip)
        .ghost()
        .small()
}

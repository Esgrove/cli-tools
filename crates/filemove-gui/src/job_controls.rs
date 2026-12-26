//! The controls of a job: its buttons and its options.

use cli_tools_filemove::{JobCommand, JobId, TransferOptions, VerifyMode};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{Anchor, Context, Div, ParentElement as _, Styled as _, div};

use crate::app::AppView;
use crate::control_ids::{FILES, MENU, PAUSE, REMOVE, RESUME, RETRY, STOP, UNATTENDED, VERIFY, of_job};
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
                command(REMOVE, IconName::Close, "Remove from the list", JobCommand::Remove)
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
        let toggle = |control, label: &'static str, is_on, change: fn(&mut TransferOptions, bool)| {
            Checkbox::new(of_job(control, id))
                .label(label)
                .checked(is_on)
                .xsmall()
                .on_change(cx.listener(move |view, is_on: &bool, _, cx| {
                    let mut changed = options;
                    change(&mut changed, *is_on);
                    view.run_command(id, JobCommand::SetOptions(changed), cx);
                }))
        };
        div()
            .flex()
            .gap_3()
            .text_xs()
            .child(toggle(
                VERIFY,
                "Verify",
                options.verify != VerifyMode::None,
                |options, is_on| {
                    options.verify = if is_on { VerifyMode::Hash } else { VerifyMode::None };
                },
            ))
            .child(toggle(
                UNATTENDED,
                "Unattended",
                options.unattended,
                |options, is_on| options.unattended = is_on,
            ))
    }
}

/// A small button of a job that shows only an icon.
pub fn icon_button(control: &'static str, id: JobId, icon: IconName, tooltip: &'static str) -> Button {
    Button::new(of_job(control, id))
        .icon(icon)
        .tooltip(tooltip)
        .accessibility_label(tooltip)
        .ghost()
        .small()
}

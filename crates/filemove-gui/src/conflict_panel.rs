//! The question about a file whose target exists, shown below the job that waits for the answer.

use cli_tools_filemove::{Conflict, ConflictAnswer, ConflictPolicy, JobCommand, JobId};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Sizable as _};
use gpui_kit::{Context, Div, ParentElement as _, Styled as _, div};

use crate::app::AppView;
use crate::control_ids::{ANSWER_OLDER, ANSWER_OVERWRITE, ANSWER_RENAME, ANSWER_SKIP, APPLY_TO_ALL, of_job};
use crate::theme::{color, palette};

/// The answers in the order of their buttons.
const ANSWERS: [(&str, &str, ConflictPolicy); 4] = [
    (ANSWER_SKIP, "Skip", ConflictPolicy::Skip),
    (ANSWER_RENAME, "Keep both", ConflictPolicy::Rename),
    (ANSWER_OLDER, "Replace if older", ConflictPolicy::Older),
    (ANSWER_OVERWRITE, "Replace", ConflictPolicy::Overwrite),
];

impl AppView {
    /// Forget the choices for jobs whose question is gone.
    pub(crate) fn forget_answered(&mut self) {
        let rows = &self.rows;
        self.apply_to_all
            .retain(|id| rows.iter().any(|row| row.id() == *id && row.status.conflict.is_some()));
    }

    /// The two files, the answers, and whether an answer counts for the whole job.
    pub(crate) fn render_conflict(&self, id: JobId, conflict: &Conflict, cx: &Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let buttons = ANSWERS.map(|(control, label, policy)| {
            let source = conflict.source.path.clone();
            let button = Button::new(of_job(control, id)).label(label).small();
            let button = match policy {
                ConflictPolicy::Overwrite => button.danger(),
                _ => button,
            };
            button.on_click(cx.listener(move |view, _, _, cx| {
                let answer = ConflictAnswer {
                    policy,
                    // The next question of the job starts without it.
                    apply_to_all: view.apply_to_all.remove(&id),
                };
                view.run_command(id, JobCommand::Answer(source.clone(), answer), cx);
            }))
        });
        div()
            .relative()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .pb_3()
            .text_sm()
            .child(
                div()
                    .text_color(color(palette(cx).warning))
                    .child(format!("{} already exists", conflict.target.path.display())),
            )
            .child(div().text_color(muted).child(conflict.describe()))
            .child(
                div().flex().items_center().gap_2().children(buttons).child(
                    Checkbox::new(of_job(APPLY_TO_ALL, id))
                        .label("Do this for all files of the job")
                        .checked(self.apply_to_all.contains(&id))
                        .on_change(cx.listener(move |view, is_on: &bool, _, cx| {
                            if *is_on {
                                view.apply_to_all.insert(id);
                            } else {
                                view.apply_to_all.remove(&id);
                            }
                            cx.notify();
                        })),
                ),
            )
    }
}

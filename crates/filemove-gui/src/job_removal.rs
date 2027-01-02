//! Taking a job that ended off the list, with a question when it could still continue.

use cli_tools_filemove::{JobCommand, JobId};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::ButtonVariant;
use gpui_kit::{Context, Window};

use crate::app::AppView;

impl AppView {
    /// Remove a job, after asking when it has files left.
    pub(crate) fn request_removal(&mut self, id: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let asks = self
            .rows
            .iter()
            .any(|row| row.id() == id && row.can_continue_after_end());
        if !asks {
            self.run_command(id, JobCommand::Remove, cx);
            return;
        }
        if window.has_active_dialog(cx) {
            return;
        }
        let view = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title(format!("Remove job {id} from the list?"))
                .description("It has files left, and a job that was removed cannot be continued. No file is deleted.")
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Keep it")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    // The view is gone only when the window closes.
                    let _ = view.update(cx, |view, cx| view.run_command(id, JobCommand::Remove, cx));
                    true
                })
        });
    }
}

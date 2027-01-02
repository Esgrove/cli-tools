//! Moving waiting jobs by dragging a row by its handle, and the menu and the keys of a row.

use cli_tools_filemove::{JobCommand, JobId, QueueMove};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::{
    Context, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString, Styled as _, WeakEntity, Window, div,
};

use crate::app::AppView;
use crate::job_row::JobRow;
use crate::theme::{color, palette};

/// Keys that remove a job. The delete key of a Mac keyboard is the backspace key of others.
const REMOVE_KEYS: &[&str] = if cfg!(target_os = "macos") {
    &["delete", "backspace"]
} else {
    &["delete"]
};

/// A job that is being dragged, which is drawn below the pointer.
#[derive(Debug, Clone)]
pub struct DraggedJob {
    /// Its number.
    pub id: JobId,
    /// What it transfers.
    label: SharedString,
}

/// What the menu of a row depends on, since the menu outlives the drawn row.
#[derive(Debug, Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "each one decides about entries of its own")]
pub struct RowMenu {
    /// The job.
    id: JobId,
    /// Whether it can change its place.
    can_move: bool,
    /// Whether it can be held still.
    can_pause: bool,
    /// Whether it can go on.
    can_resume: bool,
    /// Whether it ended.
    is_final: bool,
}

impl DraggedJob {
    /// Take hold of a job.
    pub fn new(row: &JobRow) -> Self {
        Self {
            id: row.id(),
            label: format!("{}  {}", row.id(), row.status.describe_sources()).into(),
        }
    }
}

impl Render for DraggedJob {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = palette(cx);
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(color(palette.accent))
            .text_color(color(palette.background))
            .text_sm()
            .child(self.label.clone())
    }
}

impl From<&JobRow> for RowMenu {
    fn from(row: &JobRow) -> Self {
        Self {
            id: row.id(),
            can_move: row.can_move(),
            can_pause: row.can_pause(),
            can_resume: row.can_resume(),
            is_final: row.status.state.is_final(),
        }
    }
}

impl AppView {
    /// Put a dragged job in the place of the one it was dropped on.
    pub(crate) fn drop_job(&mut self, dragged: JobId, onto: JobId, cx: &mut Context<Self>) {
        let place_of = |id| self.rows.iter().position(|row| row.id() == id);
        let (Some(from), Some(to)) = (place_of(dragged), place_of(onto)) else {
            return;
        };
        let queue_move = match from.cmp(&to) {
            std::cmp::Ordering::Less => QueueMove::After(onto),
            std::cmp::Ordering::Equal => return,
            std::cmp::Ordering::Greater => QueueMove::Before(onto),
        };
        self.run_command(dragged, JobCommand::Reorder(queue_move), cx);
    }

    /// Pause or continue the job of the focused row with Space, and remove one that ended with Delete.
    pub(crate) fn on_focused_row_key(
        &mut self,
        id: JobId,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.rows.iter().find(|row| row.id() == id) else {
            return;
        };
        if event.is_held || event.keystroke.modifiers.modified() {
            return;
        }
        let command = match event.keystroke.key.as_str() {
            "space" if row.can_pause() => JobCommand::Pause,
            "space" if row.can_resume() => JobCommand::Resume,
            key if REMOVE_KEYS.contains(&key) && row.status.state.is_final() => {
                cx.stop_propagation();
                self.request_removal(id, window, cx);
                return;
            }
            _ => return,
        };
        cx.stop_propagation();
        self.run_command(id, command, cx);
    }

    /// Change the place of the focused row with the arrow keys and Alt, and start it with Alt and Enter.
    pub(crate) fn on_row_key(&mut self, id: JobId, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let is_movable = self.rows.iter().any(|row| row.id() == id && row.can_move());
        if !is_movable || !event.keystroke.modifiers.alt {
            return;
        }
        let command = match event.keystroke.key.as_str() {
            "up" => JobCommand::Reorder(QueueMove::Up),
            "down" => JobCommand::Reorder(QueueMove::Down),
            "home" => JobCommand::Reorder(QueueMove::Top),
            "enter" => JobCommand::Start,
            _ => return,
        };
        cx.stop_propagation();
        self.run_command(id, command, cx);
    }
}

/// Fill the menu of a row with what its state allows.
pub fn fill_row_menu(menu: PopupMenu, row: RowMenu, view: &WeakEntity<AppView>) -> PopupMenu {
    let RowMenu {
        id,
        can_move,
        can_pause,
        can_resume,
        is_final,
    } = row;
    let entry = |label: &'static str, command: JobCommand| {
        let view = view.clone();
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            // The view is gone only when the window closes.
            let _ = view.update(cx, |view, cx| view.run_command(id, command.clone(), cx));
        })
    };
    let mut menu = menu;
    if can_move {
        menu = menu
            .item(entry("Start now", JobCommand::Start))
            .separator()
            .item(entry("Move to top", JobCommand::Reorder(QueueMove::Top)))
            .item(entry("Move up", JobCommand::Reorder(QueueMove::Up)))
            .item(entry("Move down", JobCommand::Reorder(QueueMove::Down)))
            .separator();
    }
    if can_pause {
        menu = menu.item(entry("Pause", JobCommand::Pause));
    }
    if can_resume {
        menu = menu.item(entry("Continue", JobCommand::Resume));
    }
    let opened = view.clone();
    menu = menu
        .item(PopupMenuItem::new("Open the target folder").on_click(move |_, _, cx| {
            let _ = opened.update(cx, |view, cx| view.open_target(id, cx));
        }))
        .separator();
    menu.item(if is_final {
        let view = view.clone();
        PopupMenuItem::new("Remove from the list").on_click(move |_, window, cx| {
            let _ = view.update(cx, |view, cx| view.request_removal(id, window, cx));
        })
    } else {
        entry("Stop", JobCommand::Cancel)
    })
}

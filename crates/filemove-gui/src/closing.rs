//! Closing the window and quitting the app without interrupting a file.
//!
//! The close button minimizes the window unless the settings say otherwise.
//! Quitting asks while files are transferred, and then finishes the files in flight without starting others.
//! The jobs that are not complete stay in the journal and continue at the next start.

use std::thread;
use std::time::Duration;

use cli_tools_common::format_size;
use cli_tools_filemove::config::CloseButton;
use cli_tools_filemove::{JobQueue, StopMode};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::{App, Context, Div, Entity, KeyBinding, ParentElement as _, Styled as _, WeakEntity, Window, div};

use crate::app::AppView;
use crate::control_ids::QUIT_NOW;
use crate::file_manager::FileManager;
use crate::job_row::count_files;
use crate::theme::{color, palette};

/// Shortcut that quits.
pub const QUIT_KEYS: &str = if cfg!(target_os = "macos") { "cmd-q" } else { "ctrl-q" };

/// Shortcut that opens the settings.
const SETTINGS_KEYS: &str = if cfg!(target_os = "macos") { "cmd-," } else { "ctrl-," };

/// Shortcut that takes the files on the clipboard.
#[cfg(windows)]
const PASTE_KEYS: &str = "ctrl-v";

/// Longest wait before the thread that waits for the last file looks again.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_mins(1);

/// Quits the app, after asking when files are transferred.
#[derive(Clone, Default, PartialEq, Eq, Debug, gpui_kit::Action)]
#[action(namespace = filemove)]
pub struct Quit;

/// Opens the settings.
#[derive(Clone, Default, PartialEq, Eq, Debug, gpui_kit::Action)]
#[action(namespace = filemove)]
pub struct OpenSettings;

/// Takes the files that were copied or cut in another program.
#[cfg(windows)]
#[derive(Clone, Default, PartialEq, Eq, Debug, gpui_kit::Action)]
#[action(namespace = filemove)]
pub struct PasteFiles;

/// What the window does outside of the view, which tests replace.
pub struct WindowActions {
    /// Minimize the window.
    pub minimize: Box<dyn Fn(&Window)>,
    /// End the app.
    pub quit: Box<dyn Fn(&App)>,
    /// Shows files and directories.
    pub file_manager: FileManager,
}

impl Default for WindowActions {
    fn default() -> Self {
        Self {
            minimize: Box::new(Window::minimize_window),
            quit: Box::new(App::quit),
            file_manager: FileManager::default(),
        }
    }
}

impl AppView {
    /// Quit, after asking whether to stop when files are transferred.
    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_finishing || window.has_active_dialog(cx) {
            return;
        }
        if !self.session.queue.is_busy() {
            (self.actions.quit)(cx);
            return;
        }
        // The question has to be seen when the shortcut or the taskbar asks to quit.
        window.activate_window();
        let view = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title("Stop the transfers and quit?")
                .description(
                    "The files that are being transferred are finished first. \
                     The rest continues when Filemove starts the next time.",
                )
                .ok_text("Finish and quit")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Keep going")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    // The view is gone only when the window closes.
                    let _ = view.update(cx, Self::finish_and_quit);
                    true
                })
        });
    }

    /// What the user sees while the last files are finished.
    pub(crate) fn render_finishing(&self, cx: &Context<Self>) -> Div {
        let left = self.session.queue.in_flight();
        let files = count_files(left.files as u64);
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child("Finishing the files that are being transferred")
            .child(
                div()
                    .text_sm()
                    .text_color(color(palette(cx).muted_foreground))
                    .child(format!("{files} and {} left", format_size(left.bytes))),
            )
            .child(
                Button::new(QUIT_NOW)
                    .label("Quit now")
                    .danger()
                    .tooltip("Stop these files too. Their sources are kept.")
                    .on_click(cx.listener(|view, _, _, _| view.session.queue.stop(StopMode::Cancel))),
            )
    }

    /// Take a click on the close button, and return whether the window closes.
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.session.queue.config().close_button {
            CloseButton::Minimize => (self.actions.minimize)(window),
            CloseButton::Quit => self.request_quit(window, cx),
        }
        false
    }

    /// Start no more files, and quit when the ones in flight are finished.
    fn finish_and_quit(&mut self, cx: &mut Context<Self>) {
        self.is_finishing = true;
        self.session.queue.stop(StopMode::Drain);
        let idle = wait_until_idle(self.session.queue.clone());
        cx.spawn(async move |view, cx| {
            // The channel closes when its thread ends, which only happens after the last file.
            let _ = idle.recv().await;
            let _ = view.update(cx, |view, cx| (view.actions.quit)(cx));
        })
        .detach();
        cx.notify();
    }
}

/// Send the close button, the shortcuts, and the menu of a window to its view.
pub fn handle_closing(view: &Entity<AppView>, window: &Window, cx: &mut App) {
    let weak = view.downgrade();
    window.on_window_should_close(cx, move |window, cx| {
        weak.update(cx, |view, cx| view.should_close(window, cx))
            .unwrap_or(true)
    });
    let handle = window.window_handle();
    let weak = view.downgrade();
    let in_window = move |cx: &mut App, action: fn(&mut AppView, &mut Window, &mut Context<AppView>)| {
        let weak: WeakEntity<AppView> = weak.clone();
        // The window can be the one that handles the shortcut right now.
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |view, cx| action(view, window, cx));
            });
        });
    };
    #[cfg(windows)]
    {
        let paste = in_window.clone();
        cx.on_action(move |_: &PasteFiles, cx| paste(cx, |_, _, cx| AppView::paste(cx)));
        cx.bind_keys([KeyBinding::new(PASTE_KEYS, PasteFiles, None)]);
    }
    let open_settings = in_window.clone();
    cx.on_action(move |_: &Quit, cx| in_window(cx, AppView::request_quit));
    cx.on_action(move |_: &OpenSettings, cx| open_settings(cx, |view, _, cx| view.open_settings(cx)));
    cx.bind_keys([
        KeyBinding::new(QUIT_KEYS, Quit, None),
        KeyBinding::new(SETTINGS_KEYS, OpenSettings, None),
    ]);
}

/// Wait on a thread until no job runs. The returned channel closes then.
fn wait_until_idle(queue: JobQueue) -> async_channel::Receiver<()> {
    let (sender, receiver) = async_channel::bounded(1);
    thread::spawn(move || {
        while !queue.wait_until_idle(IDLE_CHECK_INTERVAL) {}
        drop(sender);
    });
    receiver
}

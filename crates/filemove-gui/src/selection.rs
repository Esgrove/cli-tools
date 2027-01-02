//! Files that were chosen in Explorer, dropped on the window, or pasted, and the question where they go.
//!
//! Explorer starts one process per selected file, and each hands its file to the window.
//! The files therefore gather here until the user says what to do with them.

use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(windows)]
use cli_tools_filemove::clipboard::ClipboardFiles;
use cli_tools_filemove::{Operation, TransferJob};
#[cfg(windows)]
use gpui_kit::AppContext as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _};
use gpui_kit::{Context, Div, ParentElement as _, PathPromptOptions, Styled as _, Window, div};

use crate::app::AppView;
use crate::control_ids::{CLEAR_SELECTION, COPY_SELECTION, MOVE_SELECTION};

impl AppView {
    /// Add files that the user chose in another program.
    pub(crate) fn select(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            if !self.selection.contains(&path) {
                self.selection.push(path);
            }
        }
        cx.notify();
    }

    /// The chosen files with the buttons that ask for their target.
    pub(crate) fn render_selection(&self, cx: &Context<Self>) -> Div {
        let choose = |id, label, operation| {
            Button::new(id)
                .label(label)
                .small()
                .on_click(cx.listener(move |_, _, window, cx| Self::choose_target(operation, window, cx)))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .m_2()
            .mb_0()
            .p_3()
            .rounded(cx.theme().radius)
            .bg(cx.theme().secondary)
            .text_sm()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(describe_paths(&self.selection)),
            )
            .child(choose(COPY_SELECTION, "Copy to…", Operation::Copy).primary())
            .child(choose(MOVE_SELECTION, "Move to…", Operation::Move))
            .child(
                Button::new(CLEAR_SELECTION)
                    .icon(IconName::Close)
                    .tooltip("Leave these files alone")
                    .accessibility_label("Leave these files alone")
                    .ghost()
                    .small()
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.clear_selection();
                        cx.notify();
                    })),
            )
    }

    /// Add the files on the clipboard, which stay there until they are moved.
    #[cfg(windows)]
    pub(crate) fn paste(cx: &Context<Self>) {
        // Another program can keep the clipboard open for a while.
        let reading = cx.background_spawn(async { ClipboardFiles::read() });
        cx.spawn(async move |view, cx| {
            let read = reading.await;
            // The view is gone only when the window closes.
            let _ = view.update(cx, |view, cx| match read {
                Ok(Some(files)) => {
                    view.select(files.sources.clone(), cx);
                    view.cut_files = (files.operation == Operation::Move).then_some(files);
                }
                Ok(None) => {}
                Err(error) => view.show_result(Err(error), cx),
            });
        })
        .detach();
    }

    /// Forget the chosen files.
    fn clear_selection(&mut self) {
        self.selection.clear();
        #[cfg(windows)]
        {
            self.cut_files = None;
        }
    }

    /// Submit a job for the chosen files, which are kept when the queue refuses it.
    #[cfg_attr(
        not(windows),
        expect(unused_variables, reason = "only Windows takes moved files off the clipboard")
    )]
    fn transfer_selection(&mut self, operation: Operation, target: &Path, cx: &Context<Self>) -> Result<()> {
        let options = self.session.queue.config().transfer_options();
        let job = TransferJob::new(operation, self.selection.iter().cloned(), target, options)?;
        self.session.queue.submit(job)?;
        // The files are gone from their place soon, so they cannot be pasted again.
        #[cfg(windows)]
        if let Some(files) = self.cut_files.take_if(|_| operation == Operation::Move) {
            cx.background_spawn(async move {
                if let Err(error) = files.clear_after_move() {
                    tracing::warn!("{error:#}");
                }
            })
            .detach();
        }
        self.clear_selection();
        Ok(())
    }

    /// Ask for a directory, and transfer the chosen files into it.
    fn choose_target(operation: Operation, window: &Window, cx: &Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                match operation {
                    Operation::Copy => "Copy here",
                    Operation::Move => "Move here",
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |view, cx| {
            // A dialog without an answer was closed with the window.
            let Ok(answer) = answer.await else {
                return;
            };
            let _ = view.update(cx, |view, cx| {
                let result = answer.and_then(|paths| match paths.as_deref() {
                    Some([target, ..]) => view.transfer_selection(operation, target, cx),
                    _ => Ok(()),
                });
                view.show_result(result, cx);
            });
        })
        .detach();
    }
}

/// Name the first file and the number of the others.
fn describe_paths(paths: &[PathBuf]) -> String {
    match paths {
        [] => String::new(),
        [path] => path.display().to_string(),
        [path, others @ ..] => format!("{} and {} more", path.display(), others.len()),
    }
}

#[cfg(test)]
mod test_describe_paths {
    use super::*;

    #[test]
    fn the_first_file_is_named() {
        let paths = ["one", "two", "three"].map(PathBuf::from);
        assert_eq!(describe_paths(&paths[..1]), "one");
        assert_eq!(describe_paths(&paths), "one and 2 more");
    }
}

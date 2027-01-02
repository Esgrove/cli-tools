//! Showing the files and the target of a job in the file manager.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use cli_tools_common::{open_path, reveal_path};
use cli_tools_filemove::JobId;
use gpui_kit::{AppContext as _, Context};

use crate::app::AppView;

/// The file manager of the system, which tests replace.
#[derive(Clone)]
pub struct FileManager {
    /// Open a directory.
    pub open: PathAction,
    /// Show a file in its directory.
    pub reveal: PathAction,
}

/// Starts a program for a path.
pub type PathAction = Arc<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

impl Default for FileManager {
    fn default() -> Self {
        Self {
            open: Arc::new(open_path),
            reveal: Arc::new(reveal_path),
        }
    }
}

impl AppView {
    /// Open the directory that receives the files of a job.
    pub(crate) fn open_target(&self, id: JobId, cx: &Context<Self>) {
        if let Some(row) = self.rows.iter().find(|row| row.id() == id) {
            let open = Arc::clone(&self.actions.file_manager.open);
            Self::show_path(row.status.target.clone(), open, cx);
        }
    }

    /// Show a source or a target in the file manager.
    pub(crate) fn reveal(&self, path: PathBuf, cx: &Context<Self>) {
        Self::show_path(path, Arc::clone(&self.actions.file_manager.reveal), cx);
    }

    /// Start the file manager for a path on a background thread, and say why when it does not start.
    fn show_path(path: PathBuf, action: PathAction, cx: &Context<Self>) {
        let showing = cx.background_spawn(async move {
            // The file manager would show something else for a path that is gone.
            path.symlink_metadata()
                .and_then(|_| action(&path))
                .with_context(|| format!("Failed to show {}", path.display()))
        });
        cx.spawn(async move |view, cx| {
            if let Err(error) = showing.await {
                // The view is gone only when the window closes.
                let _ = view.update(cx, |view, cx| view.show_result(Err(error), cx));
            }
        })
        .detach();
    }
}

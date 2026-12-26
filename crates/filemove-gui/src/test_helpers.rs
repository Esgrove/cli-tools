//! A window with a real queue on temporary files, for tests that drive it.

#![expect(
    clippy::future_not_send,
    reason = "the test contexts of GPUI stay on their foreground thread"
)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use cli_tools_common::test_support::TempTree;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::{
    IndexSync, JobId, JobLocks, JobQueue, Operation, QueueSetup, SystemBackend, TransferBackend, TransferJob,
};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AnyWindowHandle, App, AppContext as _, TestAppContext, Window, WindowOptions};

use crate::app::AppView;
use crate::session::Session;
use crate::theme;

/// Longest wait for something that the engine does.
const WAIT_LIMIT: Duration = Duration::from_secs(20);

/// The main window with its queue and files.
pub struct Fixture {
    /// The files, with the sources in "from".
    pub tree: TempTree,
    /// The queue behind the window.
    pub queue: JobQueue,
    /// The window.
    pub window: AnyWindowHandle,
}

impl Fixture {
    /// Open the window for an empty queue without a journal.
    pub fn new(cx: &TestAppContext) -> Self {
        Self::with_backend(Arc::new(SystemBackend::default()), cx)
    }

    /// Open the window for a queue that transfers files with `backend`.
    pub fn with_backend(backend: Arc<dyn TransferBackend>, cx: &TestAppContext) -> Self {
        let queue = JobQueue::new(QueueSetup {
            config: FilemoveConfig::default(),
            backend,
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .unwrap();
        // The queue works on real threads, which the test clock does not know.
        cx.executor().allow_parking();
        let session = Session::for_test(queue.clone());
        let opened = Rc::new(RefCell::new(None));
        cx.update(|cx| {
            gpui_kit::init(cx);
            theme::install(cx);
            let opening = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| AppView::new(session, window, cx))
            });
            let opened = Rc::clone(&opened);
            cx.spawn(async move |_| *opened.borrow_mut() = Some(opening.await))
                .detach();
        });
        cx.run_until_parked();
        let (window, _) = opened.take().unwrap().unwrap();
        Self {
            tree: TempTree::new(),
            queue,
            window,
        }
    }

    /// Add a job that copies the files with these names from "from" into "to".
    pub fn copy(&self, names: &[&str]) -> JobId {
        let sources: Vec<PathBuf> = names
            .iter()
            .map(|name| self.tree.file_with(&format!("from/{name}"), name))
            .collect();
        let job = TransferJob::new(
            Operation::Copy,
            sources,
            &self.tree.join("to"),
            FilemoveConfig::default().transfer_options(),
        );
        self.queue.submit(job.unwrap()).unwrap()
    }

    /// Use the window as a person would.
    pub fn drive<R>(&self, cx: &mut TestAppContext, action: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        let result = cx
            .update_window(self.window, |_, window, cx| action(window, cx))
            .unwrap();
        cx.run_until_parked();
        result
    }

    /// Wait until the window shows something.
    pub async fn wait_for(&self, cx: &mut TestAppContext, condition: impl FnMut(&mut Window, &mut App) -> bool) {
        cx.wait_for(self.window, WAIT_LIMIT, condition).await;
    }
}

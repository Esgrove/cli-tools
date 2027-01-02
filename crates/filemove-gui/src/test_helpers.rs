//! A window with a real queue on temporary files, for tests that drive it.

#![expect(
    clippy::future_not_send,
    reason = "the test contexts of GPUI stay on their foreground thread"
)]

use std::cell::{Cell, RefCell};

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_channel::Sender;
use cli_tools_common::test_support::TempTree;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::test_support::{Gate, HookedBackend};
use cli_tools_filemove::{
    IndexSync, JobId, JobLocks, JobQueue, JobSnapshot, JobState, JobStatus, Operation, QueueSetup, SystemBackend,
    TransferBackend, TransferJob, TransferOptions, WindowRequest,
};
use gpui_kit::test::{TestAppContextExt as _, TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ElementId, Entity, MouseButton, TestAppContext, VisualTestContext, Window,
    WindowOptions,
};

use crate::app::AppView;
use crate::closing::{WindowActions, handle_closing};
use crate::control_ids::SETTINGS;
use crate::file_manager::{FileManager, PathAction};
use crate::session::Session;
use crate::theme;

/// Longest wait for something that the engine does.
const WAIT_LIMIT: Duration = Duration::from_secs(20);

/// Name of the config file that the settings are saved to.
pub const CONFIG_FILE: &str = "cli-tools.toml";

/// The main window with its queue and files.
pub struct Fixture {
    /// The files, with the sources in "from".
    pub tree: TempTree,
    /// The queue behind the window.
    pub queue: JobQueue,
    /// The window.
    pub window: AnyWindowHandle,
    /// Its content.
    pub view: Entity<AppView>,
    /// What closing the window did.
    pub closing: Rc<ClosingLog>,
    /// Asks something of the window as another process does.
    pub requests: Sender<WindowRequest>,
}

/// What a test sees instead of a minimized window, an app that ends, and a file manager.
#[derive(Default)]
pub struct ClosingLog {
    /// Whether the window was minimized.
    pub was_minimized: Cell<bool>,
    /// Whether the app ended.
    pub has_quit: Cell<bool>,
    /// The directories that the file manager opened.
    pub opened: Arc<Mutex<Vec<PathBuf>>>,
    /// The files that the file manager showed.
    pub revealed: Arc<Mutex<Vec<PathBuf>>>,
}

impl Fixture {
    /// Open the window for an empty queue without a journal.
    pub fn new(cx: &TestAppContext) -> Self {
        Self::with_queue(FilemoveConfig::default(), Arc::new(SystemBackend::default()), cx)
    }

    /// Open the window for a queue whose copies wait until the gate opens.
    pub fn with_gate(cx: &TestAppContext) -> (Self, Arc<Gate>) {
        Self::behind_gate(FilemoveConfig::default(), cx)
    }

    /// Open the window for a queue with a gate that transfers one file at a time.
    pub fn with_one_job_at_a_time(cx: &TestAppContext) -> (Self, Arc<Gate>) {
        let config = FilemoveConfig {
            max_jobs: NonZeroUsize::new(1),
            threads: NonZeroUsize::new(1),
            ..FilemoveConfig::default()
        };
        Self::behind_gate(config, cx)
    }

    /// Open the window for a queue with these settings and a gate.
    fn behind_gate(config: FilemoveConfig, cx: &TestAppContext) -> (Self, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        let backend = Arc::new(HookedBackend::behind_gate(&gate));
        (Self::with_queue(config, backend, cx), gate)
    }

    /// Open the window for a queue with these settings that transfers files with `backend`.
    fn with_queue(config: FilemoveConfig, backend: Arc<dyn TransferBackend>, cx: &TestAppContext) -> Self {
        let queue = JobQueue::new(QueueSetup {
            config,
            backend,
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .unwrap();
        // The queue works on real threads, which the test clock does not know.
        cx.executor().allow_parking();
        let tree = TempTree::new();
        let closing = Rc::new(ClosingLog::default());
        let (minimized, quit) = (Rc::clone(&closing), Rc::clone(&closing));
        let actions = WindowActions {
            minimize: Box::new(move |_| minimized.was_minimized.set(true)),
            quit: Box::new(move |_| quit.has_quit.set(true)),
            file_manager: FileManager {
                open: record(&closing.opened),
                reveal: record(&closing.revealed),
            },
        };
        let (requests, window_requests) = async_channel::unbounded();
        let session = Session::for_test(queue.clone(), tree.join(CONFIG_FILE), window_requests);
        let opened = Rc::new(RefCell::new(None));
        cx.update(|cx| {
            gpui_kit::init(cx);
            theme::install(cx);
            let opening = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                let view = cx.new(|cx| AppView::new(session, actions, window, cx));
                handle_closing(&view, window, cx);
                view
            });
            let opened = Rc::clone(&opened);
            cx.spawn(async move |_| *opened.borrow_mut() = Some(opening.await))
                .detach();
        });
        cx.run_until_parked();
        let (window, view) = opened.take().unwrap().unwrap();
        Self {
            tree,
            queue,
            window,
            view,
            closing,
            requests,
        }
    }

    /// The job as the queue reports it.
    pub fn job(&self, id: JobId) -> JobStatus {
        self.queue.jobs().into_iter().find(|job| job.id == id).unwrap()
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
            self.queue.config().transfer_options(),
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

    /// Open a menu and choose the entry with this label.
    pub fn choose(&self, cx: &mut TestAppContext, menu: impl Into<ElementId>, label: &str) {
        self.drive(cx, |window, cx| window.click(menu, cx));
        self.choose_entry(cx, label);
    }

    /// Choose the entry with this label in the open menu.
    pub fn choose_entry(&self, cx: &mut TestAppContext, label: &str) {
        self.drive(cx, |window, cx| {
            window.render_frame(cx);
            // A button of the row can have the same label.
            let menu = ElementId::from("popup-menu");
            let entries = window.find_all_by_label(label);
            let entry = entries.iter().find(|entry| entry.path().contains(&menu)).unwrap();
            let position = entry.bounds().center();
            window.pointer_move(position, None, cx);
            window.pointer_down(position, MouseButton::Left, cx);
            window.pointer_up(position, MouseButton::Left, cx);
        });
    }

    /// Click the close button of the window.
    pub fn close(&self, cx: &TestAppContext) {
        assert!(
            !VisualTestContext::from_window(self.window, cx).simulate_close(),
            "the view decides"
        );
        cx.run_until_parked();
    }

    /// The title of the window.
    pub fn title(&self, cx: &TestAppContext) -> String {
        VisualTestContext::from_window(self.window, cx)
            .window_title()
            .unwrap_or_default()
    }

    /// Open the settings and return their window.
    pub async fn open_settings(&self, cx: &mut TestAppContext) -> AnyWindowHandle {
        self.drive(cx, |window, cx| window.click(SETTINGS, cx));
        let view = self.view.clone();
        self.wait_for(cx, move |_, cx| view.read(cx).settings_window.is_some())
            .await;
        cx.update(|cx| self.view.read(cx).settings_window).unwrap()
    }

    /// Wait until the window shows something.
    pub async fn wait_for(&self, cx: &mut TestAppContext, condition: impl FnMut(&mut Window, &mut App) -> bool) {
        cx.wait_for(self.window, WAIT_LIMIT, condition).await;
    }

    /// Wait until the queue and the row of the job have this state.
    pub async fn wait_for_state(&self, cx: &mut TestAppContext, id: JobId, state: JobState) {
        let queue = self.queue.clone();
        let expected = move || queue.jobs().iter().any(|job| job.id == id && job.state == state);
        self.wait_for(cx, move |_, _| expected()).await;
        let view = self.view.clone();
        self.wait_for(cx, move |_, cx| {
            view.read(cx)
                .rows
                .iter()
                .any(|row| row.id() == id && row.status.state == state)
        })
        .await;
    }
}

/// A copy of "from" into "to" that did nothing so far.
pub fn job_status(id: u64, state: JobState) -> JobStatus {
    JobStatus {
        id: JobId(id),
        operation: Operation::Copy,
        source: PathBuf::from("from"),
        source_count: 1,
        target: PathBuf::from("to"),
        options: TransferOptions::default(),
        state,
        progress: JobSnapshot::default(),
        wait: None,
        conflict: None,
        message: None,
    }
}

/// Note the paths that an action gets instead of starting a program.
fn record(paths: &Arc<Mutex<Vec<PathBuf>>>) -> PathAction {
    let paths = Arc::clone(paths);
    Arc::new(move |path| {
        paths.lock().unwrap().push(path.to_path_buf());
        Ok(())
    })
}

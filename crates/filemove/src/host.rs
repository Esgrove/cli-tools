//! Taking requests of other processes for the queue of this one.
//!
//! The process that binds the pipe owns the queue, so [`QueueHost::bind`] also decides which one that is.
//! Bind it before the journal is opened, since only the owner may continue the stored jobs.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use cli_tools_common::ipc::{
    IpcAccess, IpcListener, IpcListenerOptions, IpcStream, ipc_path, read_message, wake_listener, write_message,
};

use crate::protocol::{QueueRequest, QueueResponse, WindowRequest};
use crate::queue::JobQueue;

/// Environment variable that names another pipe or socket, for tests.
pub const QUEUE_PATH_ENV: &str = "FILEMOVE_IPC_PATH";

/// Shortest time between two messages to a subscriber.
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);

/// Longest time without a message to a subscriber, which shows whether it is still there.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Longest wait for a client on a Unix socket.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

/// The bound pipe of the process that owns the queue.
pub struct QueueHost {
    /// Path of the pipe.
    path: PathBuf,
    /// The pipe.
    listener: IpcListener,
}

/// Answers requests until it is dropped.
pub struct QueueServer {
    /// Path of the pipe.
    path: PathBuf,
    /// Ends the thread.
    shutdown: Arc<AtomicBool>,
    /// Waits for clients.
    thread: Option<JoinHandle<()>>,
}

impl QueueHost {
    /// Become the owner of the queue at `path`, which usually is [`queue_path`].
    ///
    /// # Errors
    /// Returns an error if another process owns the queue or the pipe cannot be created.
    pub fn bind(path: &Path) -> Result<Self> {
        let options = IpcListenerOptions {
            access: IpcAccess::Owner,
            read_timeout: CLIENT_TIMEOUT,
            write_timeout: CLIENT_TIMEOUT,
        };
        Ok(Self {
            path: path.to_path_buf(),
            listener: IpcListener::bind(path, options)?,
        })
    }

    /// Answer the requests for `queue` in the background. Clients that connected meanwhile are waiting.
    ///
    /// `on_window_request` is called on a thread of the server when a client asks something of the window.
    #[must_use]
    pub fn serve(
        self,
        queue: JobQueue,
        on_window_request: impl Fn(WindowRequest) + Send + Sync + 'static,
    ) -> QueueServer {
        let shutdown = Arc::new(AtomicBool::new(false));
        let server_shutdown = Arc::clone(&shutdown);
        let listener = self.listener;
        let thread = thread::spawn(move || {
            let client_shutdown = Arc::clone(&server_shutdown);
            // The listener tries again by itself, and nobody could do more about its errors.
            listener.serve(&server_shutdown, drop, move |stream| {
                // An error means that the client is gone.
                let _ = answer(stream, &queue, &on_window_request, &client_shutdown);
            });
        });
        QueueServer {
            path: self.path,
            shutdown,
            thread: Some(thread),
        }
    }
}

impl Drop for QueueServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        wake_listener(&self.path);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Path of the pipe of this user, unless [`QUEUE_PATH_ENV`] names another one.
#[must_use]
pub fn queue_path() -> PathBuf {
    // Pipe names are shared by all users of a computer, unlike the directory of a socket.
    let user = std::env::var("USERNAME").unwrap_or_default();
    ipc_path(QUEUE_PATH_ENV, "filemove", &pipe_name(&user))
}

/// Name of the pipe of a user, without characters that separate the parts of a path.
fn pipe_name(user: &str) -> String {
    format!("filemove-queue-{}", user.replace(['\\', '/'], "-"))
}

/// Answer the one request of a client.
fn answer(
    mut stream: &IpcStream,
    queue: &JobQueue,
    on_window_request: &impl Fn(WindowRequest),
    shutdown: &AtomicBool,
) -> Result<()> {
    let message = read_message(&mut stream)?;
    let response = match QueueRequest::decode(&message) {
        Ok(QueueRequest::Subscribe) => return send_updates(stream, queue, shutdown),
        Ok(QueueRequest::Window(request)) => {
            on_window_request(request);
            Ok(QueueResponse::Done)
        }
        Ok(QueueRequest::List) => Ok(QueueResponse::Jobs(queue.jobs())),
        Ok(QueueRequest::Submit(job)) => queue.submit(job).map(QueueResponse::Submitted),
        Ok(QueueRequest::Command(id, command)) => queue.command(id, command).map(|()| QueueResponse::Done),
        Err(error) => Err(error),
    };
    let response = response.unwrap_or_else(|error| QueueResponse::Refused(format!("{error:#}")));
    write_message(&mut stream, &response.encode()?)
}

/// Send the jobs whenever they changed, until the client is gone or the server ends.
fn send_updates(mut stream: &IpcStream, queue: &JobQueue, shutdown: &AtomicBool) -> Result<()> {
    let mut sent = None;
    while !shutdown.load(Ordering::Relaxed) {
        let jobs = queue.jobs();
        let is_due = sent
            .as_ref()
            .is_none_or(|(sent_jobs, time): &(_, Instant)| *sent_jobs != jobs || time.elapsed() >= HEARTBEAT_INTERVAL);
        if is_due {
            write_message(&mut stream, &QueueResponse::Jobs(jobs.clone()).encode()?)?;
            sent = Some((jobs, Instant::now()));
        }
        thread::sleep(UPDATE_INTERVAL);
    }
    Ok(())
}

#[cfg(test)]
mod test_queue_host {
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    use cli_tools_common::ipc::{connect, exchange};
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::client::QueueClient;
    use crate::config::FilemoveConfig;
    use crate::index_sync::IndexSync;
    use crate::job::{JobId, JobState, Operation, TransferJob};
    use crate::options::TransferOptions;
    use crate::queue::{JobCommand, QueueSetup};
    use crate::transfer::{JobLocks, SystemBackend};

    /// A queue with its server and a client for it.
    struct Setup {
        tree: TempTree,
        path: PathBuf,
        server: QueueServer,
        client: QueueClient,
        /// Number of times a client asked for the window.
        shown: Arc<AtomicU32>,
    }

    impl Setup {
        fn new() -> Self {
            let tree = TempTree::new();
            tree.file_with("from/one.txt", "one");
            let path = unique_path(&tree);
            let host = QueueHost::bind(&path).unwrap();
            let queue = JobQueue::new(QueueSetup {
                config: FilemoveConfig::default(),
                backend: Arc::new(SystemBackend::default()),
                locks: JobLocks::new(None),
                journal: None,
                index: IndexSync::new(Duration::ZERO, |_| {}),
            })
            .unwrap();
            let shown = Arc::new(AtomicU32::new(0));
            let counter = Arc::clone(&shown);
            Self {
                server: host.serve(queue, move |_| {
                    counter.fetch_add(1, Ordering::Relaxed);
                }),
                shown,
                client: QueueClient::new(path.clone()),
                path,
                tree,
            }
        }

        fn job(&self) -> TransferJob {
            TransferJob::new(
                Operation::Copy,
                [self.tree.join("from")],
                &self.tree.join("to"),
                TransferOptions::default(),
            )
            .unwrap()
        }
    }

    /// A pipe or socket that no other test uses.
    fn unique_path(tree: &TempTree) -> PathBuf {
        static NEXT_NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NEXT_NUMBER.fetch_add(1, Ordering::Relaxed);
        if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\filemove-test-{}-{number}", std::process::id()))
        } else {
            tree.join("queue.sock")
        }
    }

    #[test]
    fn a_submitted_job_is_run_and_followed() {
        let setup = Setup::new();
        let id = setup.client.submit(setup.job()).unwrap().unwrap();
        let mut last = None;
        let is_running = setup
            .client
            .subscribe(|jobs| {
                last = jobs.into_iter().find(|job| job.id == id);
                last.as_ref().is_some_and(|job| job.state != JobState::Finished)
            })
            .unwrap();
        assert!(is_running);
        assert_eq!(last.unwrap().progress.files_done, 1);
        assert!(setup.tree.exists("to/from/one.txt"));

        setup.client.command(id, JobCommand::Remove).unwrap().unwrap();
        assert_eq!(setup.client.jobs().unwrap(), Some(Vec::new()));
    }

    #[test]
    fn a_refused_request_names_the_reason() {
        let setup = Setup::new();
        let error = setup.client.command(JobId(9), JobCommand::Pause).unwrap_err();
        assert_eq!(error.to_string(), "There is no job 9");

        let stream = connect(&setup.path, CLIENT_TIMEOUT).unwrap();
        let response = exchange(stream, CLIENT_TIMEOUT, |mut stream| {
            write_message(&mut stream, &[0, 1, 2])?;
            QueueResponse::decode(&read_message(&mut stream)?)
        });
        let QueueResponse::Refused(reason) = response.unwrap() else {
            panic!("the message was accepted");
        };
        assert!(reason.contains("another version"), "{reason}");
    }

    #[test]
    fn only_one_process_owns_the_queue() {
        let setup = Setup::new();
        assert!(QueueHost::bind(&setup.path).is_err());
        assert!(setup.client.is_running());

        let Setup {
            tree,
            path,
            server,
            client,
            shown,
        } = setup;
        client.ask_window(WindowRequest::Show).unwrap().unwrap();
        assert_eq!(shown.load(Ordering::Relaxed), 1);
        drop(server);
        assert!(!client.is_running());
        assert_eq!(client.jobs().unwrap(), None);
        assert_eq!(client.ask_window(WindowRequest::Show).unwrap(), None);
        assert_eq!(client.command(JobId(1), JobCommand::Pause).unwrap(), None);
        assert!(!client.subscribe(|_| true).unwrap());
        drop(QueueHost::bind(&path).unwrap());
        drop(tree);
    }

    #[test]
    fn every_user_has_a_pipe() {
        assert_eq!(pipe_name("some one"), "filemove-queue-some one");
        assert_eq!(pipe_name(r"domain\user"), "filemove-queue-domain-user");
    }
}

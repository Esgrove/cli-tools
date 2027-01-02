//! What a launch of the program asks for, and which process does it.
//!
//! The entries in the context menu of Explorer and its shell extension start this program for every operation.
//! The first process owns the queue and opens the window. Every other one hands its request over and ends.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use anyhow::{Context as _, Result};
use clap::Subcommand;
#[cfg(windows)]
use cli_tools_filemove::clipboard::ClipboardFiles;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::{JobQueue, Operation, QueueClient, QueueHost, TransferJob, WindowRequest};
#[cfg(windows)]
use windows::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
#[cfg(windows)]
use windows::core::{HSTRING, w};

/// Longest time a launch tries to take over the queue of a process that is ending.
const TAKE_OVER_WAIT: Duration = Duration::from_secs(5);

/// Delay between two attempts to take it over.
const TAKE_OVER_INTERVAL: Duration = Duration::from_millis(20);

/// A list of files with their target.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct ListArgs {
    /// File with one path per line
    #[arg(value_name = "LIST", value_hint = clap::ValueHint::FilePath)]
    list: PathBuf,

    /// Directory that receives the files
    #[arg(value_name = "TARGET", value_hint = clap::ValueHint::DirPath)]
    target: PathBuf,
}

/// What the process that owns the queue does for a launch.
pub struct LaunchRequest {
    /// The transfer to add.
    job: Option<TransferJob>,
    /// What the window shows, unless the transfer is all.
    window: Option<WindowRequest>,
    /// The cut or copied files that the transfer took.
    #[cfg(windows)]
    clipboard: Option<ClipboardFiles>,
}

/// Commands that Explorer runs.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum LaunchCommand {
    /// Copy or move the files on the clipboard into a directory, as they were copied or cut
    #[cfg(windows)]
    Paste {
        /// Directory that receives the files
        #[arg(value_name = "TARGET", value_hint = clap::ValueHint::DirPath)]
        target: PathBuf,
    },

    /// Show files in the window, which asks where they go
    Select {
        /// Files and directories to copy or move
        #[arg(value_name = "PATH", value_hint = clap::ValueHint::AnyPath, required = true)]
        paths: Vec<PathBuf>,
    },

    /// Copy the files in a list, one per line, and delete the list
    CopyList(ListArgs),

    /// Move the files in a list, one per line, and delete the list
    MoveList(ListArgs),
}

impl ListArgs {
    /// Read and delete the list.
    fn job(&self, operation: Operation) -> Result<TransferJob> {
        let content =
            fs::read_to_string(&self.list).with_context(|| format!("Failed to read {}", self.list.display()))?;
        let job = new_job(operation, content.lines().map(PathBuf::from).collect(), &self.target)?;
        if let Err(error) = fs::remove_file(&self.list) {
            tracing::warn!("Failed to delete {}: {error}", self.list.display());
        }
        Ok(job)
    }
}

impl LaunchRequest {
    /// Read everything that the command needs.
    pub fn new(command: Option<LaunchCommand>) -> Result<Self> {
        let mut request = Self {
            job: None,
            window: None,
            #[cfg(windows)]
            clipboard: None,
        };
        match command {
            None => request.window = Some(WindowRequest::Show),
            Some(LaunchCommand::Select { paths }) => {
                let paths = paths.iter().map(std::path::absolute).collect::<Result<_, _>>()?;
                request.window = Some(WindowRequest::Select(paths));
            }
            Some(LaunchCommand::CopyList(args)) => request.job = Some(args.job(Operation::Copy)?),
            Some(LaunchCommand::MoveList(args)) => request.job = Some(args.job(Operation::Move)?),
            #[cfg(windows)]
            Some(LaunchCommand::Paste { target }) => {
                let files = ClipboardFiles::read()?.context("There are no files on the clipboard")?;
                request.job = Some(new_job(files.operation, files.sources.clone(), &target)?);
                request.clipboard = Some(files);
            }
        }
        Ok(request)
    }

    /// Become the owner of the queue at `path`, or hand the request to the process that owns it and return `None`.
    pub fn claim_queue(&self, path: &Path) -> Result<Option<QueueHost>> {
        self.claim_queue_within(path, TAKE_OVER_WAIT)
    }

    /// Carry out the request in the process that owns the queue, and return what its window shows.
    pub fn run(self, queue: &JobQueue) -> Result<Option<WindowRequest>> {
        if let Some(job) = self.job.clone() {
            queue.submit(job)?;
        }
        self.finish();
        Ok(self.window)
    }

    /// Claim the queue, and try for up to `wait` to take it over from a process that is ending.
    fn claim_queue_within(&self, path: &Path, wait: Duration) -> Result<Option<QueueHost>> {
        let client = QueueClient::new(path.to_path_buf());
        let start = Instant::now();
        loop {
            let refused = match QueueHost::bind(path) {
                Ok(host) => return Ok(Some(host)),
                Err(error) => error,
            };
            // The pipe also exists when its owner does not answer, which the error of the client describes.
            match self.hand_over(&client) {
                Ok(Some(())) => {
                    self.finish();
                    return Ok(None);
                }
                // The owner ended after it refused the pipe, so this process can have it in a moment.
                Ok(None) if start.elapsed() < wait => {}
                Ok(None) => return Err(refused),
                // It ended before it answered. A transfer may be stored by then, and must not be added twice.
                Err(error) if self.job.is_none() && is_disconnected(&error) && start.elapsed() < wait => {}
                Err(error) => return Err(error),
            }
            thread::sleep(TAKE_OVER_INTERVAL);
        }
    }

    /// Send the request to the process that owns the queue, or return `None` when there is none.
    fn hand_over(&self, client: &QueueClient) -> Result<Option<()>> {
        match (&self.job, &self.window) {
            (Some(job), _) => Ok(client.submit(job.clone())?.map(drop)),
            (None, Some(window)) => client.ask_window(window.clone()),
            (None, None) => Ok(Some(())),
        }
    }

    /// Forget the files that were cut, so they are not pasted twice.
    #[cfg_attr(
        not(windows),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "only Windows has a clipboard with cut files"
        )
    )]
    fn finish(&self) {
        #[cfg(windows)]
        if let Some(Err(error)) = self.clipboard.as_ref().map(ClipboardFiles::clear_after_move) {
            tracing::warn!("{error:#}");
        }
    }
}

/// Tell the user why a launch from Explorer did nothing.
pub fn show_error(error: &anyhow::Error) {
    tracing::error!("{error:#}");
    #[cfg(windows)]
    {
        let message = HSTRING::from(format!("{error:#}"));
        #[expect(unsafe_code, reason = "calls the Win32 message box API")]
        // SAFETY: Both texts outlive the call, and the box has no owner.
        unsafe {
            MessageBoxW(None, &message, w!("Filemove"), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
        }
    }
}

/// Whether the other process closed the connection.
fn is_disconnected(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        // The server closed this connection and not the whole pipe, which has no error kind of its own.
        #[cfg(windows)]
        if error.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED.0.cast_signed()) {
            return true;
        }
        matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        )
    })
}

/// Create a job with the settings of the user.
fn new_job(operation: Operation, sources: Vec<PathBuf>, target: &Path) -> Result<TransferJob> {
    let config = FilemoveConfig::load().context("Failed to read the settings")?;
    TransferJob::new(operation, sources, target, config.transfer_options())
}

#[cfg(test)]
mod test_launch {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, mpsc};

    use cli_tools_common::ipc::{
        IpcAccess, IpcListener, IpcListenerOptions, IpcStream, read_message, wake_listener, write_message,
    };
    use cli_tools_common::test_support::TempTree;
    use cli_tools_filemove::{IndexSync, JobLocks, QueueSetup, SystemBackend};

    use super::*;

    /// A request without a transfer.
    fn select(paths: &[&str]) -> LaunchRequest {
        LaunchRequest::new(Some(LaunchCommand::Select {
            paths: paths.iter().map(PathBuf::from).collect(),
        }))
        .unwrap()
    }

    /// Pipe or socket of one test.
    fn queue_path(tree: &TempTree) -> PathBuf {
        if cfg!(windows) {
            let name = tree.path().file_name().unwrap().to_string_lossy().into_owned();
            PathBuf::from(format!(r"\\.\pipe\filemove-launch-test-{name}"))
        } else {
            tree.join("queue.sock")
        }
    }

    /// A queue without a journal.
    fn queue() -> JobQueue {
        JobQueue::new(QueueSetup {
            config: FilemoveConfig::default(),
            backend: Arc::new(SystemBackend::default()),
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .unwrap()
    }

    /// Launch the program for every name at the same time, as Explorer does for the selected files.
    ///
    /// Returns the host of the launch that owns the queue, if one does, and its name.
    /// `start` gets them as soon as they are known, while the other launches wait for an answer.
    fn launch_at_once(path: &Path, names: &[String], start: impl FnOnce(Option<(QueueHost, String)>)) {
        let barrier = Barrier::new(names.len());
        let (sender, hosts) = mpsc::channel();
        thread::scope(|scope| {
            for name in names {
                let (barrier, sender) = (&barrier, sender.clone());
                scope.spawn(move || {
                    let request = select(&[name]);
                    barrier.wait();
                    if let Some(host) = request.claim_queue(path).expect("no launch is lost") {
                        sender.send((host, name.clone())).unwrap();
                    }
                });
            }
            drop(sender);
            start(hosts.recv().ok());
            assert!(hosts.recv().is_err(), "only one launch owns the queue");
        });
    }

    /// A request with a transfer.
    fn transfer(tree: &TempTree) -> LaunchRequest {
        let source = tree.file_with("from/one.txt", "one");
        let options = FilemoveConfig::default().transfer_options();
        let mut request = select(&["unused"]);
        request.window = None;
        request.job = Some(TransferJob::new(Operation::Copy, [source], &tree.join("to"), options).unwrap());
        request
    }

    /// Claim the queue of a process that treats each client with `handler` and ends after the third one.
    ///
    /// Also returns the number of clients that it had.
    fn claim_from(
        request: &LaunchRequest,
        path: &Path,
        wait: Duration,
        handler: impl Fn(&IpcStream) + Send + Sync + 'static,
    ) -> (Result<Option<QueueHost>>, usize) {
        let options = IpcListenerOptions {
            access: IpcAccess::Owner,
            read_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
        };
        let listener = IpcListener::bind(path, options).unwrap();
        let clients = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let served = (Arc::clone(&clients), Arc::clone(&shutdown));
        thread::scope(|scope| {
            scope.spawn(|| {
                listener.serve(&shutdown, drop, move |stream| {
                    let (clients, shutdown) = &served;
                    if clients.fetch_add(1, Ordering::SeqCst) == 2 {
                        shutdown.store(true, Ordering::SeqCst);
                    }
                    handler(stream);
                });
            });
            let claimed = request.claim_queue_within(path, wait);
            if !shutdown.swap(true, Ordering::SeqCst) {
                wake_listener(path);
            }
            (claimed, clients.load(Ordering::SeqCst))
        })
    }

    /// The files of all requests so far, sorted.
    fn selected(requests: &mpsc::Receiver<WindowRequest>) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = requests
            .try_iter()
            .flat_map(|request| match request {
                WindowRequest::Select(paths) => paths,
                WindowRequest::Show => Vec::new(),
            })
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_hundred_launches_at_once_all_arrive() {
        let tree = TempTree::new();
        let path = queue_path(&tree);
        let names: Vec<String> = (0..100).map(|number| format!("{number:03}.txt")).collect();
        let absolute = |names: &[String]| -> Vec<PathBuf> {
            names.iter().map(|name| std::path::absolute(name).unwrap()).collect()
        };
        let (sender, requests) = mpsc::channel();
        let (mut server, mut owner) = (None, String::new());

        // The first process needs a while to open its database, and answers nobody until then.
        launch_at_once(&path, &names, |host| {
            let (host, name) = host.expect("one launch owns the queue");
            owner = name;
            thread::sleep(Duration::from_secs(3));
            server = Some(host.serve(queue(), move |request| sender.send(request).unwrap()));
        });
        let others: Vec<String> = names.iter().filter(|name| **name != owner).cloned().collect();
        assert_eq!(selected(&requests), absolute(&others));

        // The window is open now, and the user selects the files again.
        launch_at_once(&path, &names, |host| assert!(host.is_none()));
        assert_eq!(selected(&requests), absolute(&names));
        drop(server);
    }

    #[test]
    fn a_launch_while_the_window_closes_takes_over_the_queue() {
        let tree = TempTree::new();
        let path = queue_path(&tree);
        for _ in 0..50 {
            let host = select(&["one"]).claim_queue(&path).unwrap().unwrap();
            let server = host.serve(queue(), |_| {});
            thread::scope(|scope| {
                let launch = scope.spawn(|| select(&["two"]).claim_queue(&path).map(drop));
                drop(server);
                launch.join().unwrap().unwrap();
            });
        }
    }

    #[test]
    fn a_launch_takes_over_from_a_process_that_ends_without_an_answer() {
        let tree = TempTree::new();
        let (claimed, clients) = claim_from(&select(&["one"]), &queue_path(&tree), TAKE_OVER_WAIT, |_| {});
        assert!(claimed.unwrap().is_some());
        assert_eq!(clients, 3);
    }

    #[test]
    fn a_launch_gives_up_when_the_wait_is_over() {
        let tree = TempTree::new();
        let (claimed, clients) = claim_from(&select(&["one"]), &queue_path(&tree), Duration::ZERO, |_| {});
        assert!(claimed.is_err());
        assert_eq!(clients, 1);
    }

    #[test]
    fn a_transfer_without_an_answer_is_not_sent_again() {
        let tree = TempTree::new();
        let (claimed, clients) = claim_from(&transfer(&tree), &queue_path(&tree), TAKE_OVER_WAIT, |_| {});
        assert!(claimed.is_err());
        assert_eq!(clients, 1);
    }

    #[test]
    fn an_answer_that_makes_no_sense_is_not_asked_for_again() {
        let tree = TempTree::new();
        let (claimed, clients) = claim_from(&select(&["one"]), &queue_path(&tree), TAKE_OVER_WAIT, |mut stream| {
            read_message(&mut stream).unwrap();
            write_message(&mut stream, b"nonsense").unwrap();
        });
        assert!(claimed.is_err());
        assert_eq!(clients, 1);
    }

    /// Windows refuses to create a pipe outside of its directory, and finds none there.
    #[cfg(windows)]
    #[test]
    fn a_queue_that_nobody_owns_or_can_create_is_an_error_after_the_wait() {
        let tree = TempTree::new();
        let wait = Duration::from_millis(200);
        let start = Instant::now();
        assert!(select(&["one"]).claim_queue_within(&tree.join("queue"), wait).is_err());
        assert!(start.elapsed() >= wait);
    }

    #[test]
    fn a_second_process_hands_its_request_over() {
        let tree = TempTree::new();
        let path = queue_path(&tree);
        let host = select(&["one"]).claim_queue(&path).unwrap().unwrap();
        let queue = queue();
        let (sender, requests) = mpsc::channel();
        let _server = host.serve(queue.clone(), move |request| sender.send(request).unwrap());

        assert!(select(&["two"]).claim_queue(&path).unwrap().is_none());
        let absolute = std::path::absolute("two").unwrap();
        assert_eq!(requests.recv().unwrap(), WindowRequest::Select(vec![absolute]));

        let mut request = transfer(&tree);
        assert!(request.claim_queue(&path).unwrap().is_none());
        assert_eq!(queue.jobs().len(), 1);
        assert!(requests.try_recv().is_err());
        // A second copy into the same directory would wait for an answer about the existing file.
        request.job.as_mut().unwrap().target = tree.join("again");
        assert_eq!(request.run(&queue).unwrap(), None);
        assert_eq!(queue.jobs().len(), 2);
        assert!(queue.wait_until_idle(Duration::from_secs(30)));
    }

    #[test]
    fn a_list_is_read_once() {
        let tree = TempTree::new();
        let (one, two) = (tree.join("ä one.txt"), tree.join("two"));
        let args = ListArgs {
            list: tree.file_with("list.txt", format!("{}\n{}\n", one.display(), two.display())),
            target: tree.join("to"),
        };
        let job = args.job(Operation::Move).unwrap();
        let sources: Vec<_> = job.sources.iter().map(|source| source.path.clone()).collect();
        assert_eq!(sources, [one, two]);
        assert_eq!(job.operation, Operation::Move);
        assert!(!args.list.exists());
        args.job(Operation::Move).unwrap_err();
    }
}

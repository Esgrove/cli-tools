//! What a launch of the program asks for, and which process does it.
//!
//! The entries in the context menu of Explorer and its shell extension start this program for every operation.
//! The first process owns the queue and opens the window. Every other one hands its request over and ends.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use clap::Subcommand;
#[cfg(windows)]
use cli_tools_filemove::clipboard::ClipboardFiles;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::{JobQueue, Operation, QueueClient, QueueHost, TransferJob, WindowRequest};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
#[cfg(windows)]
use windows::core::{HSTRING, w};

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
        QueueHost::bind(path).map(Some).or_else(|error| {
            // The pipe also exists when its owner does not answer, which the error of the client describes.
            let client = QueueClient::new(path.to_path_buf());
            let answered = match (&self.job, &self.window) {
                (Some(job), _) => client.submit(job.clone())?.map(drop),
                (None, Some(window)) => client.ask_window(window.clone())?,
                (None, None) => Some(()),
            };
            answered.context(error)?;
            self.finish();
            Ok(None)
        })
    }

    /// Carry out the request in the process that owns the queue, and return what its window shows.
    pub fn run(self, queue: &JobQueue) -> Result<Option<WindowRequest>> {
        if let Some(job) = self.job.clone() {
            queue.submit(job)?;
        }
        self.finish();
        Ok(self.window)
    }

    /// Forget the files that were cut, so they are not pasted twice.
    #[cfg_attr(
        not(windows),
        expect(clippy::unused_self, reason = "only Windows has a clipboard with cut files")
    )]
    const fn finish(&self) {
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

/// Create a job with the settings of the user.
fn new_job(operation: Operation, sources: Vec<PathBuf>, target: &Path) -> Result<TransferJob> {
    let config = FilemoveConfig::load().context("Failed to read the settings")?;
    TransferJob::new(operation, sources, target, config.transfer_options())
}

#[cfg(test)]
mod test_launch {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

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

    #[test]
    fn a_second_process_hands_its_request_over() {
        let tree = TempTree::new();
        let path = queue_path(&tree);
        let host = select(&["one"]).claim_queue(&path).unwrap().unwrap();
        let queue = JobQueue::new(QueueSetup {
            config: FilemoveConfig::default(),
            backend: Arc::new(SystemBackend::default()),
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .unwrap();
        let (sender, requests) = mpsc::channel();
        let _server = host.serve(queue.clone(), move |request| sender.send(request).unwrap());

        assert!(select(&["two"]).claim_queue(&path).unwrap().is_none());
        let absolute = std::path::absolute("two").unwrap();
        assert_eq!(requests.recv().unwrap(), WindowRequest::Select(vec![absolute]));

        let source = tree.file_with("from/one.txt", "one");
        let mut request = select(&["unused"]);
        request.window = None;
        let options = FilemoveConfig::default().transfer_options();
        request.job = Some(TransferJob::new(Operation::Copy, [source], &tree.join("to"), options).unwrap());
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

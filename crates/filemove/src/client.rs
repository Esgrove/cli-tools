//! Sending jobs and commands to the process that owns the queue.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use cli_tools_common::ipc::{IpcStream, connect, exchange, read_message, write_message};

use crate::host::queue_path;
use crate::job::{JobId, TransferJob};
use crate::protocol::{QueueRequest, QueueResponse, WindowRequest};
use crate::queue::{JobCommand, JobStatus};

/// Longest wait for the pipe while other clients use it.
///
/// Explorer starts one process per selected file, and the first one answers nobody until its database is open.
const CONNECT_WAIT: Duration = Duration::from_secs(15);

/// Longest wait for an answer. A new job is answered once the queue has stored it.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);

/// Talks to the queue of another process.
///
/// Its methods return `None` when no process owns a queue, and an error when the queue refuses.
#[derive(Debug, Clone)]
pub struct QueueClient {
    /// Path of the pipe.
    path: PathBuf,
}

impl QueueClient {
    /// Create a client for the queue at `path`.
    #[must_use]
    pub const fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Whether a process owns the queue.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.connect().is_ok_and(|stream| stream.is_some())
    }

    /// Add a job at the end of the queue, and return its number.
    ///
    /// # Errors
    /// Returns an error if the queue refuses the job or does not answer.
    pub fn submit(&self, job: TransferJob) -> Result<Option<JobId>> {
        match self.request(&QueueRequest::Submit(job))? {
            None => Ok(None),
            Some(QueueResponse::Submitted(id)) => Ok(Some(id)),
            Some(_) => Err(unexpected_response()),
        }
    }

    /// Every job in the order of the queue.
    ///
    /// # Errors
    /// Returns an error if the queue does not answer.
    pub fn jobs(&self) -> Result<Option<Vec<JobStatus>>> {
        match self.request(&QueueRequest::List)? {
            None => Ok(None),
            Some(QueueResponse::Jobs(jobs)) => Ok(Some(jobs)),
            Some(_) => Err(unexpected_response()),
        }
    }

    /// Ask something of the window of the queue.
    ///
    /// # Errors
    /// Returns an error if the queue does not answer.
    pub fn ask_window(&self, request: WindowRequest) -> Result<Option<()>> {
        self.confirm(&QueueRequest::Window(request))
    }

    /// Change a job.
    ///
    /// # Errors
    /// Returns an error if the queue refuses the command or does not answer.
    pub fn command(&self, id: JobId, command: JobCommand) -> Result<Option<()>> {
        self.confirm(&QueueRequest::Command(id, command))
    }

    /// Pass every job to `on_jobs` now and after each change, until it returns false or the queue ends.
    ///
    /// Returns whether a process owned a queue at the start.
    ///
    /// # Errors
    /// Returns an error if the queue refuses or sends something else.
    pub fn subscribe(&self, mut on_jobs: impl FnMut(Vec<JobStatus>) -> bool) -> Result<bool> {
        let Some(stream) = self.connect()? else {
            return Ok(false);
        };
        let mut stream = &stream;
        write_message(&mut stream, &QueueRequest::Subscribe.encode()?)?;
        while let Ok(message) = read_message(&mut stream) {
            let QueueResponse::Jobs(jobs) = accepted(QueueResponse::decode(&message)?)? else {
                return Err(unexpected_response());
            };
            if !on_jobs(jobs) {
                break;
            }
        }
        Ok(true)
    }

    /// Send a request that is answered without data.
    fn confirm(&self, request: &QueueRequest) -> Result<Option<()>> {
        match self.request(request)? {
            None => Ok(None),
            Some(QueueResponse::Done) => Ok(Some(())),
            Some(_) => Err(unexpected_response()),
        }
    }

    /// Send a request and wait for its answer.
    fn request(&self, request: &QueueRequest) -> Result<Option<QueueResponse>> {
        let message = request.encode()?;
        let Some(stream) = self.connect()? else {
            return Ok(None);
        };
        let response = exchange(stream, RESPONSE_TIMEOUT, move |mut stream| {
            write_message(&mut stream, &message)?;
            read_message(&mut stream)
        });
        accepted(QueueResponse::decode(&response?)?).map(Some)
    }

    /// Connect to the owner of the queue, if there is one.
    fn connect(&self) -> Result<Option<IpcStream>> {
        match connect(&self.path, CONNECT_WAIT) {
            Ok(stream) => Ok(Some(stream)),
            // A socket file can be left behind by a process that crashed.
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                Ok(None)
            }
            Err(error) => Err(error).context("Failed to connect to the running queue"),
        }
    }
}

impl Default for QueueClient {
    /// A client for the queue of this user.
    fn default() -> Self {
        Self::new(queue_path())
    }
}

/// Turn a refusal into an error.
fn accepted(response: QueueResponse) -> Result<QueueResponse> {
    match response {
        QueueResponse::Refused(reason) => Err(anyhow::anyhow!(reason)),
        response => Ok(response),
    }
}

/// The error for an answer that does not fit the request.
fn unexpected_response() -> anyhow::Error {
    anyhow::anyhow!("The queue sent an unexpected answer")
}

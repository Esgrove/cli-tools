//! The requests that other processes send to the queue, and its answers.
//!
//! Every message starts with [`PROTOCOL_VERSION`] and goes on as postcard.
//! Tools of different versions refuse each other's messages, so a tool that was updated
//! while an older window still runs says so instead of misreading it.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::job::{JobId, TransferJob};
use crate::queue::{JobCommand, JobStatus};

/// Version of the messages. Every change of a type that they contain needs a new one.
pub const PROTOCOL_VERSION: u8 = 2;

/// What another process asks of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueRequest {
    /// Add a job at the end of the queue. Answered with [`QueueResponse::Submitted`].
    Submit(TransferJob),
    /// Send every job. Answered with [`QueueResponse::Jobs`].
    List,
    /// Change a job. Answered with [`QueueResponse::Done`].
    Command(JobId, JobCommand),
    /// Send every job now and after each change, until the connection closes.
    Subscribe,
    /// Do something in the window of the queue. Answered with [`QueueResponse::Done`].
    Window(WindowRequest),
}

/// What another process asks of the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowRequest {
    /// Come to the front.
    Show,
    /// Come to the front and ask where these files go.
    Select(Vec<PathBuf>),
}

/// What the queue answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueResponse {
    /// The job was stored under this number.
    Submitted(JobId),
    /// Every job in the order of the queue.
    Jobs(Vec<JobStatus>),
    /// The command was carried out.
    Done,
    /// The request could not be carried out, for the given reason.
    Refused(String),
}

impl QueueRequest {
    /// Read a message that another process sent.
    ///
    /// # Errors
    /// Returns an error if the message is from another version or not a request.
    pub fn decode(message: &[u8]) -> Result<Self> {
        decode(message)
    }

    /// Turn the request into a message.
    ///
    /// # Errors
    /// Returns an error if a path is not valid Unicode.
    pub fn encode(&self) -> Result<Vec<u8>> {
        encode(self)
    }
}

impl QueueResponse {
    /// Read a message of the queue.
    ///
    /// # Errors
    /// Returns an error if the message is from another version or not a response.
    pub fn decode(message: &[u8]) -> Result<Self> {
        decode(message)
    }

    /// Turn the response into a message.
    ///
    /// Paths that are not valid Unicode are replaced with a readable form, since they are only shown.
    ///
    /// # Errors
    /// Returns an error if the response cannot be encoded.
    pub fn encode(mut self) -> Result<Vec<u8>> {
        if let Self::Jobs(jobs) = &mut self {
            jobs.iter_mut().for_each(make_paths_unicode);
        }
        encode(&self)
    }
}

/// Encode a value behind the version.
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    postcard::to_extend(value, vec![PROTOCOL_VERSION]).context("The queue takes no paths that are not valid Unicode")
}

/// Decode a value behind the version. Nothing may follow it.
fn decode<'a, T: Deserialize<'a>>(message: &'a [u8]) -> Result<T> {
    let (version, content) = message.split_first().context("The message is empty")?;
    anyhow::ensure!(
        *version == PROTOCOL_VERSION,
        "The other process runs another version of filemove"
    );
    let (value, rest) = postcard::take_from_bytes(content).context("The message cannot be read")?;
    anyhow::ensure!(rest.is_empty(), "The message is too long");
    Ok(value)
}

/// Replace the parts of the shown paths that are not valid Unicode.
fn make_paths_unicode(status: &mut JobStatus) {
    let conflict = status.conflict.iter_mut();
    let shown = conflict
        .flat_map(|conflict| [&mut conflict.source.path, &mut conflict.target.path])
        .chain(&mut status.progress.current);
    for path in shown {
        if path.to_str().is_none() {
            *path = PathBuf::from(path.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod test_protocol {
    use std::ffi::OsString;
    #[cfg(not(windows))]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;
    use std::path::Path;

    use proptest::prelude::*;

    use super::*;
    use crate::conflict::{Conflict, ConflictAnswer, ConflictFile};
    use crate::job::{JobState, Operation};
    use crate::observer::JobSnapshot;
    use crate::options::{ConflictPolicy, TransferOptions};
    use crate::queue::JobMessage;
    use crate::scheduler::{QueueMove, WaitReason};

    fn job() -> TransferJob {
        TransferJob::new(
            Operation::Move,
            ["one", "two"].map(PathBuf::from),
            Path::new("target"),
            TransferOptions::default(),
        )
        .unwrap()
    }

    fn status() -> JobStatus {
        let file = |path: &str| ConflictFile {
            path: PathBuf::from(path),
            size: 5,
            modified: None,
        };
        JobStatus {
            id: JobId(3),
            operation: Operation::Copy,
            source: PathBuf::from("source"),
            source_count: 2,
            target: PathBuf::from("target"),
            options: TransferOptions::default(),
            state: JobState::Waiting,
            progress: JobSnapshot::default(),
            wait: Some(WaitReason::Job(JobId(2))),
            conflict: Some(Conflict {
                source: file("a"),
                target: file("b"),
            }),
            message: Some(JobMessage::warning("message")),
        }
    }

    #[test]
    fn requests_and_responses_round_trip() {
        let answer = ConflictAnswer {
            policy: ConflictPolicy::Rename,
            apply_to_all: true,
        };
        for request in [
            QueueRequest::Submit(job()),
            QueueRequest::List,
            QueueRequest::Subscribe,
            QueueRequest::Window(WindowRequest::Show),
            QueueRequest::Window(WindowRequest::Select(vec![PathBuf::from("one"), PathBuf::from("two")])),
            QueueRequest::Command(JobId(1), JobCommand::Pause),
            QueueRequest::Command(JobId(1), JobCommand::Exclude(PathBuf::from("a"))),
            QueueRequest::Command(JobId(1), JobCommand::Reorder(QueueMove::After(JobId(2)))),
            QueueRequest::Command(JobId(1), JobCommand::Answer(PathBuf::from("a"), answer)),
        ] {
            assert_eq!(QueueRequest::decode(&request.encode().unwrap()).unwrap(), request);
        }
        for response in [
            QueueResponse::Submitted(JobId(300)),
            QueueResponse::Jobs(vec![status()]),
            QueueResponse::Done,
            QueueResponse::Refused("reason".to_string()),
        ] {
            let message = response.clone().encode().unwrap();
            assert_eq!(QueueResponse::decode(&message).unwrap(), response);
        }
    }

    #[test]
    fn messages_of_other_versions_and_broken_ones_are_refused() {
        let mut message = QueueRequest::List.encode().unwrap();
        message.push(0);
        QueueRequest::decode(&message).unwrap_err();
        message.pop();
        message[0] += 1;
        let error = QueueRequest::decode(&message).unwrap_err().to_string();
        assert!(error.contains("another version"), "{error}");
        QueueRequest::decode(&[]).unwrap_err();
        QueueRequest::decode(&[PROTOCOL_VERSION]).unwrap_err();
    }

    /// A path that is not valid Unicode.
    #[cfg(windows)]
    fn broken_path() -> PathBuf {
        PathBuf::from(OsString::from_wide(&[0x61, 0xD800]))
    }

    /// A path that is not valid Unicode.
    #[cfg(not(windows))]
    fn broken_path() -> PathBuf {
        PathBuf::from(OsString::from_vec(vec![0x61, 0xFF]))
    }

    #[test]
    fn a_path_that_is_not_unicode_is_shown_but_not_submitted() {
        let mut job = job();
        job.sources[0].path = broken_path();
        QueueRequest::Submit(job).encode().unwrap_err();

        let mut status = status();
        status.progress.current = Some(broken_path());
        let message = QueueResponse::Jobs(vec![status]).encode().unwrap();
        let QueueResponse::Jobs(jobs) = QueueResponse::decode(&message).unwrap() else {
            panic!("the response changed its kind");
        };
        assert_eq!(jobs[0].progress.current, Some(PathBuf::from("a\u{fffd}")));
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(mut message in proptest::collection::vec(any::<u8>(), 1..200)) {
            message[0] = PROTOCOL_VERSION;
            if let Ok(request) = QueueRequest::decode(&message) {
                prop_assert_eq!(QueueRequest::decode(&request.encode().unwrap()).unwrap(), request);
            }
            let _ = QueueResponse::decode(&message);
        }
    }
}

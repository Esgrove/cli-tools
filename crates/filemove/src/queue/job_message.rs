//! The latest problem of a whole job, with how much it matters.

use serde::{Deserialize, Serialize};

/// Something that concerns a whole job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobMessage {
    /// How much it matters.
    pub kind: JobMessageKind,
    /// What happened.
    pub text: String,
}

/// How much a message matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobMessageKind {
    /// The files are transferred, but something around them may not be as expected.
    Warning,
    /// The job failed, its state could not be stored, or a file needs the attention of the user.
    Error,
}

impl JobMessage {
    /// Create a message about something that stops no file.
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            kind: JobMessageKind::Warning,
            text: text.into(),
        }
    }

    /// Create a message about a failure.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: JobMessageKind::Error,
            text: text.into(),
        }
    }
}

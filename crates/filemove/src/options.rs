//! How a job transfers its files: verification, conflicts, threads, and the metadata it keeps.

use std::fmt;
use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

/// Options of one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOptions {
    /// How each copy is compared with its source.
    pub verify: VerifyMode,
    /// What happens when a target already exists.
    pub conflict: ConflictPolicy,
    /// Never ask. A file whose conflict policy is to ask is skipped.
    pub unattended: bool,
    /// Number of threads for small files, or `None` to take it from the types of the drives.
    pub threads: Option<NonZeroUsize>,
    /// Keep the alternate data streams on Windows.
    pub streams: bool,
}

/// How a copy is compared with its source before the source of a move is removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum VerifyMode {
    /// Trust the writes.
    None,
    /// Compare the sizes.
    Size,
    /// Read the copy back from the drive and compare its hash with that of the source.
    #[default]
    Hash,
}

/// What happens when a different file already exists at the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum ConflictPolicy {
    /// Ask what to do.
    #[default]
    Ask,
    /// Keep the existing file and leave the source alone.
    Skip,
    /// Replace the existing file.
    Overwrite,
    /// Replace the existing file when it is older than the source, and skip it otherwise.
    Older,
    /// Keep both by giving the transferred file a new name.
    Rename,
}

impl TransferOptions {
    /// The conflict policy that applies, which never asks in an unattended job.
    #[must_use]
    pub const fn effective_conflict(&self) -> ConflictPolicy {
        match self.conflict {
            ConflictPolicy::Ask if self.unattended => ConflictPolicy::Skip,
            policy => policy,
        }
    }
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            verify: VerifyMode::default(),
            conflict: ConflictPolicy::default(),
            unattended: false,
            threads: None,
            streams: true,
        }
    }
}

impl fmt::Display for VerifyMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::None => "none",
            Self::Size => "size",
            Self::Hash => "hash",
        })
    }
}

impl fmt::Display for ConflictPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ask => "ask",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
            Self::Older => "older",
            Self::Rename => "rename",
        })
    }
}

#[cfg(test)]
mod test_transfer_options {
    use super::*;

    #[test]
    fn only_an_unattended_job_replaces_asking_with_skipping() {
        for policy in [
            ConflictPolicy::Ask,
            ConflictPolicy::Skip,
            ConflictPolicy::Overwrite,
            ConflictPolicy::Older,
            ConflictPolicy::Rename,
        ] {
            let mut options = TransferOptions {
                conflict: policy,
                ..TransferOptions::default()
            };
            assert_eq!(options.effective_conflict(), policy);
            options.unattended = true;
            let expected = if policy == ConflictPolicy::Ask {
                ConflictPolicy::Skip
            } else {
                policy
            };
            assert_eq!(options.effective_conflict(), expected);
        }
    }
}

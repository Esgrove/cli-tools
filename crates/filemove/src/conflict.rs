//! Deciding what happens to a file whose target already exists.
//!
//! A policy that asks goes through a [`ConflictResolver`], which a front end implements.
//! [`ConflictGate`] makes sure that only one question is open at a time,
//! and remembers an answer that applies to the rest of the job.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use cli_tools_common::{FileNameParts, format_size, split_file_name};
use serde::{Deserialize, Serialize};

use crate::options::ConflictPolicy;

/// Two different files that want the same path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// The file being transferred.
    pub source: ConflictFile,
    /// The file that already exists at the target.
    pub target: ConflictFile,
}

/// One side of a conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictFile {
    /// Absolute path of the file.
    pub path: PathBuf,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, when the file system knows it.
    pub modified: Option<SystemTime>,
}

/// The answer to a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictAnswer {
    /// What to do. Answering with [`ConflictPolicy::Ask`] skips the file.
    pub policy: ConflictPolicy,
    /// Apply the answer to every later conflict of the job without asking again.
    pub apply_to_all: bool,
}

/// Applies the conflict policy of one job, asking at most one question at a time.
pub struct ConflictGate<'a> {
    /// The answer that applies to all files, once there is one.
    answer: Mutex<Option<ConflictPolicy>>,
    /// The front end that answers.
    resolver: &'a dyn ConflictResolver,
}

/// Answers the conflicts of a job whose policy is to ask.
pub trait ConflictResolver: Send + Sync {
    /// Decide what happens to the file. The transfer of the file waits for the answer.
    ///
    /// Returns `None` when the job stops before there is an answer.
    /// The file counts as not transferred then, so it is asked about again when the job continues.
    fn resolve(&self, conflict: &Conflict) -> Option<ConflictAnswer>;
}

/// A [`ConflictResolver`] that skips every file, for jobs that nobody watches.
#[derive(Debug, Clone, Copy, Default)]
pub struct SkipConflicts;

/// What to do with a file whose target exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictDecision {
    /// Leave both files alone.
    Skip,
    /// Replace the existing file.
    Overwrite,
    /// Transfer the file under a new name.
    Rename,
    /// Leave the file for the next run of the job, since this one stops.
    Stop,
}

impl Conflict {
    /// How the two files differ, as one sentence.
    #[must_use]
    pub fn describe(&self) -> String {
        let age = match (self.source.modified, self.target.modified) {
            (Some(source), Some(target)) if target < source => "older",
            (Some(source), Some(target)) if target > source => "newer",
            (Some(_), Some(_)) => "equally old",
            _ => "existing",
        };
        format!(
            "The {age} target has {}, the source has {}",
            format_size(self.target.size),
            format_size(self.source.size)
        )
    }
}

impl<'a> ConflictGate<'a> {
    /// Create the gate of a job.
    pub fn new(resolver: &'a dyn ConflictResolver) -> Self {
        Self {
            answer: Mutex::new(None),
            resolver,
        }
    }

    /// Decide what happens to a file, asking when `policy` says so.
    ///
    /// The policy comes with every call, since it can change while a job runs.
    /// Other conflicts wait while a question is open, since its answer may apply to them too.
    pub fn decide(&self, policy: ConflictPolicy, conflict: &Conflict) -> ConflictDecision {
        if policy != ConflictPolicy::Ask {
            return apply_policy(policy, conflict);
        }
        let mut remembered = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(policy) = *remembered {
            return apply_policy(policy, conflict);
        }
        let Some(answer) = self.resolver.resolve(conflict) else {
            return ConflictDecision::Stop;
        };
        if answer.apply_to_all {
            *remembered = Some(answer.policy);
        }
        drop(remembered);
        apply_policy(answer.policy, conflict)
    }
}

impl ConflictResolver for SkipConflicts {
    fn resolve(&self, _: &Conflict) -> Option<ConflictAnswer> {
        Some(ConflictAnswer {
            policy: ConflictPolicy::Skip,
            apply_to_all: true,
        })
    }
}

/// Decide what a policy does with a conflict. Asking counts as skipping here.
#[must_use]
pub fn apply_policy(policy: ConflictPolicy, conflict: &Conflict) -> ConflictDecision {
    match policy {
        ConflictPolicy::Ask | ConflictPolicy::Skip => ConflictDecision::Skip,
        ConflictPolicy::Overwrite => ConflictDecision::Overwrite,
        ConflictPolicy::Rename => ConflictDecision::Rename,
        // Without both times nothing shows that the existing file is older, so it is kept.
        ConflictPolicy::Older => match (conflict.source.modified, conflict.target.modified) {
            (Some(source), Some(target)) if target < source => ConflictDecision::Overwrite,
            _ => ConflictDecision::Skip,
        },
    }
}

/// The name that keeps both files, numbered from 2, such as `clip (2).mkv` for `clip.mkv`.
///
/// The number goes before the extension of a file, as [`split_file_name`] finds it.
/// A directory has no extension, so its number goes to the end.
#[must_use]
pub fn numbered_path(path: &Path, is_directory: bool, number: u32) -> PathBuf {
    let whole_name = FileNameParts {
        stem: path.file_name().unwrap_or_default(),
        extension: None,
    };
    let parts = (!is_directory).then(|| split_file_name(path)).flatten();
    let FileNameParts { stem, extension } = parts.unwrap_or(whole_name);
    let mut name = OsString::from(stem);
    name.push(format!(" ({number})"));
    if let Some(extension) = extension {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// The first numbered name of `path` that `is_free` accepts.
///
/// Returns `None` when every number is taken.
pub fn free_numbered_path(path: &Path, is_directory: bool, mut is_free: impl FnMut(&Path) -> bool) -> Option<PathBuf> {
    (2..=u32::MAX)
        .map(|number| numbered_path(path, is_directory, number))
        .find(|candidate| is_free(candidate))
}

#[cfg(test)]
mod test_conflict_policy {
    use std::time::Duration;

    use super::*;

    fn conflict(source_time: Option<u64>, target_time: Option<u64>) -> Conflict {
        let file = |path: &str, seconds: Option<u64>| ConflictFile {
            path: PathBuf::from(path),
            size: 1,
            modified: seconds.map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        };
        Conflict {
            source: file("source", source_time),
            target: file("target", target_time),
        }
    }

    #[test]
    fn the_description_says_which_file_is_older() {
        for (source, target, expected) in [
            (Some(2), Some(1), "older"),
            (Some(1), Some(2), "newer"),
            (Some(1), Some(1), "equally old"),
            (None, Some(1), "existing"),
        ] {
            assert_eq!(
                conflict(source, target).describe(),
                format!("The {expected} target has 1 B, the source has 1 B")
            );
        }
    }

    #[test]
    fn every_policy_has_its_decision() {
        let conflict = conflict(Some(1), Some(2));
        for (policy, expected) in [
            (ConflictPolicy::Ask, ConflictDecision::Skip),
            (ConflictPolicy::Skip, ConflictDecision::Skip),
            (ConflictPolicy::Overwrite, ConflictDecision::Overwrite),
            (ConflictPolicy::Rename, ConflictDecision::Rename),
        ] {
            assert_eq!(apply_policy(policy, &conflict), expected);
        }
    }

    #[test]
    fn only_a_target_known_to_be_older_is_overwritten() {
        for (source, target, expected) in [
            (Some(2), Some(1), ConflictDecision::Overwrite),
            (Some(1), Some(1), ConflictDecision::Skip),
            (Some(1), Some(2), ConflictDecision::Skip),
            (None, Some(1), ConflictDecision::Skip),
            (Some(1), None, ConflictDecision::Skip),
            (None, None, ConflictDecision::Skip),
        ] {
            assert_eq!(
                apply_policy(ConflictPolicy::Older, &conflict(source, target)),
                expected,
                "{source:?} {target:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_conflict_gate {
    use std::collections::VecDeque;

    use super::*;

    /// Gives its answers in order and counts the questions.
    struct Answers(Mutex<VecDeque<ConflictAnswer>>);

    impl ConflictResolver for Answers {
        fn resolve(&self, _: &Conflict) -> Option<ConflictAnswer> {
            self.0.lock().unwrap().pop_front()
        }
    }

    fn conflict() -> Conflict {
        let file = ConflictFile {
            path: PathBuf::from("file"),
            size: 0,
            modified: None,
        };
        Conflict {
            source: file.clone(),
            target: file,
        }
    }

    const fn answer(policy: ConflictPolicy, apply_to_all: bool) -> ConflictAnswer {
        ConflictAnswer { policy, apply_to_all }
    }

    #[test]
    fn asks_for_each_file_until_an_answer_applies_to_all() {
        let answers = Answers(Mutex::new(VecDeque::from([
            answer(ConflictPolicy::Overwrite, false),
            answer(ConflictPolicy::Skip, false),
            answer(ConflictPolicy::Rename, true),
        ])));
        let gate = ConflictGate::new(&answers);

        let decisions: Vec<_> = (0..5).map(|_| gate.decide(ConflictPolicy::Ask, &conflict())).collect();

        assert_eq!(
            decisions,
            [
                ConflictDecision::Overwrite,
                ConflictDecision::Skip,
                ConflictDecision::Rename,
                ConflictDecision::Rename,
                ConflictDecision::Rename,
            ]
        );
    }

    #[test]
    fn a_question_without_an_answer_stops_the_file_and_is_asked_again() {
        let answers = Answers(Mutex::default());
        let gate = ConflictGate::new(&answers);
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Stop);
        answers
            .0
            .lock()
            .unwrap()
            .push_back(answer(ConflictPolicy::Rename, false));
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Rename);
    }

    #[test]
    fn never_asks_when_the_policy_decides() {
        let answers = Answers(Mutex::default());
        let gate = ConflictGate::new(&answers);
        assert_eq!(
            gate.decide(ConflictPolicy::Overwrite, &conflict()),
            ConflictDecision::Overwrite
        );
    }

    #[test]
    fn answering_with_ask_for_all_skips_instead_of_asking_forever() {
        let answers = Answers(Mutex::new(VecDeque::from([answer(ConflictPolicy::Ask, true)])));
        let gate = ConflictGate::new(&answers);
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Skip);
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Skip);
    }

    #[test]
    fn the_skipping_resolver_skips_everything() {
        let gate = ConflictGate::new(&SkipConflicts);
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Skip);
        assert_eq!(gate.decide(ConflictPolicy::Ask, &conflict()), ConflictDecision::Skip);
    }
}

#[cfg(test)]
mod test_numbered_path {
    use super::*;

    #[test]
    fn the_number_goes_before_the_extension() {
        for (path, expected) in [
            ("clip.mkv", "clip (2).mkv"),
            ("show/clip.mkv", "show/clip (2).mkv"),
            ("archive.tar.gz", "archive.tar (2).gz"),
            ("README", "README (2)"),
            (".gitignore", ".gitignore (2)"),
            ("clip (2).mkv", "clip (2) (2).mkv"),
        ] {
            assert_eq!(numbered_path(Path::new(path), false, 2), PathBuf::from(expected));
        }
    }

    #[test]
    fn a_name_without_an_extension_is_numbered_at_its_end() {
        for (path, is_directory, expected) in [
            ("Dr. Strangelove 1964", true, "Dr. Strangelove 1964 (2)"),
            ("v1.2", true, "v1.2 (2)"),
            ("Dr. Strangelove 1964", false, "Dr. Strangelove 1964 (2)"),
            ("Vol. 2 notes", false, "Vol. 2 notes (2)"),
        ] {
            assert_eq!(numbered_path(Path::new(path), is_directory, 2), PathBuf::from(expected));
        }
    }

    #[test]
    fn taken_numbers_are_passed_over() {
        let taken = [PathBuf::from("clip (2).mkv"), PathBuf::from("clip (3).mkv")];
        let free = free_numbered_path(Path::new("clip.mkv"), false, |path| {
            !taken.iter().any(|name| name == path)
        });
        assert_eq!(free, Some(PathBuf::from("clip (4).mkv")));
    }
}

#[cfg(test)]
mod test_numbered_path_properties {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Keeping both files of any number of equal names never produces a name twice, in the directory of the original.
        #[test]
        fn property_kept_names_never_collide(
            names in proptest::collection::vec("[a-c]{1,2}( \\([2-3]\\))?(\\. ?[xy])?", 1..40),
            is_directory in any::<bool>(),
        ) {
            let mut taken = HashSet::new();
            for name in &names {
                let path = Path::new("directory").join(name);
                let kept = if taken.contains(&path) {
                    free_numbered_path(&path, is_directory, |candidate| !taken.contains(candidate)).unwrap()
                } else {
                    path.clone()
                };
                prop_assert_eq!(kept.parent(), path.parent());
                if !is_directory {
                    let extension = |path: &Path| split_file_name(path).and_then(|parts| parts.extension.map(OsString::from));
                    prop_assert_eq!(extension(&kept), extension(&path));
                }
                prop_assert!(taken.insert(kept));
            }
            prop_assert_eq!(taken.len(), names.len());
        }
    }
}

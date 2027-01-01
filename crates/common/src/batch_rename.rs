//! Two-phase batch renaming that handles chains and swap cycles safely.
//!
//! When a batch of renames contains chains (`a -> b`, `b -> c`) or cycles (`a <-> b`),
//! naive sequential renaming fails with false collisions or overwrites inputs before they move.
//! `BatchRenamer` stages the sources that another entry renames onto into temporary sibling paths first,
//! moves every entry to its final target in a second phase, and moves the staged files back when either phase fails.
//! Two entries with the same target are rejected before anything moves,
//! and restoring a staged file never replaces another file.
//! `BatchRenamer::plan` tells what a batch would do without touching a file.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::file_handling::{
    OverwritePolicy, RenameOutcome, paths_refer_to_same_entry, safe_rename, unique_sibling_path,
};
use crate::into_nfc;

/// One planned rename operation in a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameEntry {
    /// Original path on disk.
    pub source: PathBuf,
    /// Desired destination path.
    pub target: PathBuf,
}

/// Result for one entry processed by [`BatchRenamer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchRenameOutcome {
    /// Original path.
    pub source: PathBuf,
    /// Requested destination path.
    pub target: PathBuf,
    /// Whether the entry was renamed, skipped, or unchanged.
    pub status: BatchRenameStatus,
}

/// A file that a failed batch had to leave at its temporary path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedFile {
    /// Original path, which something else occupies or which cannot be written.
    pub source: PathBuf,
    /// Path that holds the file.
    pub temporary_path: PathBuf,
}

/// Failure of a batch, with the entries that were already renamed before it stopped.
#[derive(Debug)]
pub struct BatchRenameError {
    /// The error that stopped the batch.
    pub error: io::Error,
    /// Entries renamed before the error, so callers can still record those changes.
    pub completed: Vec<BatchRenameOutcome>,
    /// Files that could not go back to their original paths, which the error message names too.
    pub stranded: Vec<StrandedFile>,
}

/// Executes a batch of renames safely across chains, cycles, and case-only changes.
#[derive(Debug, Clone, Copy)]
pub struct BatchRenamer {
    /// What happens to a target that exists and is not a source of the batch.
    policy: OverwritePolicy,
    /// Suffix of the temporary names of staged files.
    temporary_suffix: &'static str,
}

/// What a batch will do with its entries.
struct BatchPlan {
    /// Outcome of every entry that is not renamed, by entry index.
    outcomes: Vec<Option<BatchRenameOutcome>>,
    /// Indices of the entries to rename, in order.
    planned: Vec<usize>,
    /// Indices of the entries whose source is the target of another entry.
    colliding: HashSet<usize>,
}

/// An entry on its way to its target during two-phase execution.
struct PendingRename {
    /// Index of the entry in the batch.
    index: usize,
    /// Original path of the file.
    original_source: PathBuf,
    /// Path that holds the file when it was staged, or `None` while it is at its original path.
    temporary_path: Option<PathBuf>,
    /// Final path of the file.
    target: PathBuf,
}

/// Candidate index of active batch sources so existing targets can be matched without quadratic stat calls.
struct SourceLookup {
    #[cfg(unix)]
    by_inode: HashMap<(u64, u64), Vec<usize>>,
    #[cfg(not(unix))]
    by_name: HashMap<String, Vec<usize>>,
}

/// Outcome status of one entry processed by [`BatchRenamer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchRenameStatus {
    /// Entry was moved to its target path.
    Renamed,
    /// Target already existed outside the batch and policy was [`OverwritePolicy::Skip`].
    SkippedExisting,
    /// Source and target referred to the same path and spelling.
    Unchanged,
}

impl BatchRenameEntry {
    /// Construct a new batch rename entry.
    #[must_use]
    pub const fn new(source: PathBuf, target: PathBuf) -> Self {
        Self { source, target }
    }

    /// The outcome of this entry with the given status.
    fn outcome(&self, status: BatchRenameStatus) -> BatchRenameOutcome {
        BatchRenameOutcome {
            source: self.source.clone(),
            target: self.target.clone(),
            status,
        }
    }
}

impl BatchRenameError {
    /// The kind of the underlying I/O error.
    #[must_use]
    pub fn kind(&self) -> io::ErrorKind {
        self.error.kind()
    }
}

impl fmt::Display for BatchRenameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.error)?;
        if !self.completed.is_empty() {
            write!(formatter, " after renaming {} entries", self.completed.len())?;
        }
        Ok(())
    }
}

impl std::error::Error for BatchRenameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<io::Error> for BatchRenameError {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            completed: Vec::new(),
            stranded: Vec::new(),
        }
    }
}

impl BatchRenamer {
    /// Create a batch renamer with the given overwrite policy for pre-existing external targets.
    #[must_use]
    pub const fn new(policy: OverwritePolicy) -> Self {
        Self {
            policy,
            temporary_suffix: "batch-rename-tmp",
        }
    }

    /// Use `suffix` for the names of staged files, so a file left behind by a failure shows which tool staged it.
    #[must_use]
    pub const fn with_temporary_suffix(mut self, suffix: &'static str) -> Self {
        self.temporary_suffix = suffix;
        self
    }

    /// Return what [`Self::execute`] would do with each entry, without renaming anything.
    ///
    /// An entry that would be renamed has the status [`BatchRenameStatus::Renamed`].
    ///
    /// # Errors
    /// Returns an error if two entries share a target, a source is missing,
    /// or an external target conflicts under [`OverwritePolicy::Error`].
    pub fn plan(&self, entries: &[BatchRenameEntry]) -> Result<Vec<BatchRenameOutcome>, BatchRenameError> {
        let mut plan = self.prepare(entries)?;
        for &index in &plan.planned {
            if let (Some(entry), Some(slot)) = (entries.get(index), plan.outcomes.get_mut(index)) {
                *slot = Some(entry.outcome(BatchRenameStatus::Renamed));
            }
        }
        Ok(plan.outcomes.into_iter().flatten().collect())
    }

    /// Execute all planned renames in two phases so chains and swap cycles succeed without clobbering.
    ///
    /// Only a source that another entry renames onto goes through a temporary path.
    ///
    /// # Errors
    /// Returns an error if two entries share a target, a required source is missing,
    /// an external target conflicts under [`OverwritePolicy::Error`], or a filesystem rename fails.
    /// The error lists the entries that were already renamed when it happened,
    /// and every file that could not be moved back from its temporary path.
    pub fn execute(&self, entries: &[BatchRenameEntry]) -> Result<Vec<BatchRenameOutcome>, BatchRenameError> {
        let BatchPlan {
            mut outcomes,
            planned,
            colliding,
        } = self.prepare(entries)?;

        let pending = self.stage_entries(entries, &planned, &colliding)?;
        if let Err(mut error) = self.commit_entries(&pending, &mut outcomes) {
            error.completed = outcomes
                .into_iter()
                .flatten()
                .filter(|outcome| outcome.status == BatchRenameStatus::Renamed)
                .collect();
            return Err(error);
        }

        Ok(outcomes.into_iter().flatten().collect())
    }

    /// Check every entry and decide which ones are renamed and which of them have to be staged.
    fn prepare(self, entries: &[BatchRenameEntry]) -> Result<BatchPlan, BatchRenameError> {
        let mut outcomes: Vec<Option<BatchRenameOutcome>> = vec![None; entries.len()];
        let mut active_indices: Vec<usize> = Vec::with_capacity(entries.len());
        let mut source_metadata: Vec<fs::Metadata> = Vec::with_capacity(entries.len());

        // Stat every source up front so missing inputs fail immediately, and mark identical paths unchanged.
        for (index, (entry, slot)) in entries.iter().zip(&mut outcomes).enumerate() {
            let metadata = fs::symlink_metadata(&entry.source)
                .map_err(|error| with_context(&error, &format!("Failed to read {}", entry.source.display())))?;
            source_metadata.push(metadata);
            if entry.source == entry.target {
                *slot = Some(entry.outcome(BatchRenameStatus::Unchanged));
                continue;
            }
            active_indices.push(index);
        }

        // Two entries with the same target would leave one of them nowhere to go.
        let mut target_keys: HashSet<String> = HashSet::with_capacity(active_indices.len());
        for entry in active_indices.iter().filter_map(|&index| entries.get(index)) {
            if !target_keys.insert(path_key(&entry.target)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Several entries rename to the same target: {}", entry.target.display()),
                )
                .into());
            }
        }

        self.plan_entries(entries, &source_metadata, &active_indices, outcomes)
    }

    /// Filter active entries against existing external targets and propagate skips across blocked chains.
    fn plan_entries(
        self,
        entries: &[BatchRenameEntry],
        source_metadata: &[fs::Metadata],
        active_indices: &[usize],
        mut outcomes: Vec<Option<BatchRenameOutcome>>,
    ) -> Result<BatchPlan, BatchRenameError> {
        let source_lookup = SourceLookup::from_active_entries(entries, source_metadata, active_indices);
        let mut planned_set: HashSet<usize> = active_indices.iter().copied().collect();
        let mut vacating_sources: HashMap<usize, Vec<usize>> = HashMap::new();

        for &index in active_indices {
            let Some(entry) = entries.get(index) else {
                continue;
            };
            let Ok(target_metadata) = fs::symlink_metadata(&entry.target) else {
                continue;
            };
            let vacators = source_lookup.vacating_indices(entries, &entry.target, &target_metadata);
            if vacators.is_empty() {
                match self.policy {
                    OverwritePolicy::Skip => {
                        planned_set.remove(&index);
                        if let Some(slot) = outcomes.get_mut(index) {
                            *slot = Some(entry.outcome(BatchRenameStatus::SkippedExisting));
                        }
                    }
                    OverwritePolicy::Error => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("Target already exists: {}", entry.target.display()),
                        )
                        .into());
                    }
                    OverwritePolicy::Overwrite => {}
                }
            } else {
                vacating_sources.insert(index, vacators);
            }
        }

        if self.policy == OverwritePolicy::Skip {
            propagate_blocked_targets(
                entries,
                active_indices,
                &vacating_sources,
                &mut planned_set,
                &mut outcomes,
            );
        }

        let planned: Vec<usize> = active_indices
            .iter()
            .copied()
            .filter(|index| planned_set.contains(index))
            .collect();
        // An entry that only changes the spelling of its own name is its own vacator and needs no staging.
        let colliding = planned
            .iter()
            .filter_map(|index| Some((index, vacating_sources.get(index)?)))
            .flat_map(|(index, vacators)| vacators.iter().filter(move |vacator| *vacator != index))
            .copied()
            .collect();
        Ok(BatchPlan {
            outcomes,
            planned,
            colliding,
        })
    }

    /// Move each entry to its final destination, moving the remaining staged files back on error.
    fn commit_entries(
        self,
        pending: &[PendingRename],
        outcomes: &mut [Option<BatchRenameOutcome>],
    ) -> Result<(), BatchRenameError> {
        for (position, item) in pending.iter().enumerate() {
            let status = match safe_rename(item.current_path(), &item.target, self.policy) {
                Ok(RenameOutcome::Renamed | RenameOutcome::CaseRenamed) => BatchRenameStatus::Renamed,
                Ok(RenameOutcome::SkippedExisting) => {
                    // A file appeared at the target after planning, so a staged source goes back.
                    if let Err(error) = item.restore() {
                        let remaining = pending.get(position + 1..).unwrap_or_default();
                        let mut error = roll_back(remaining, error);
                        error.stranded.extend(item.stranded());
                        return Err(error);
                    }
                    BatchRenameStatus::SkippedExisting
                }
                Ok(RenameOutcome::Unchanged) => BatchRenameStatus::Unchanged,
                Err(error) => {
                    let remaining = pending.get(position..).unwrap_or_default();
                    let message = format!(
                        "Failed to rename {} to {}",
                        item.original_source.display(),
                        item.target.display()
                    );
                    return Err(roll_back(remaining, with_context(&error, &message)));
                }
            };
            if let Some(slot) = outcomes.get_mut(item.index) {
                *slot = Some(BatchRenameOutcome {
                    source: item.original_source.clone(),
                    target: item.target.clone(),
                    status,
                });
            }
        }
        Ok(())
    }

    /// Move the source of every colliding entry to a unique temporary sibling path, rolling back on any failure.
    ///
    /// Returns every planned entry in order with the path that holds its file.
    fn stage_entries(
        self,
        entries: &[BatchRenameEntry],
        planned: &[usize],
        colliding: &HashSet<usize>,
    ) -> Result<Vec<PendingRename>, BatchRenameError> {
        let mut pending: Vec<PendingRename> = Vec::with_capacity(planned.len());
        for &index in planned {
            let Some(entry) = entries.get(index) else {
                continue;
            };
            let temporary_path = if colliding.contains(&index) {
                let temporary_path = unique_sibling_path(&entry.source, self.temporary_suffix);
                if let Err(error) = safe_rename(&entry.source, &temporary_path, OverwritePolicy::Error) {
                    let message = format!("Failed to stage {}", entry.source.display());
                    return Err(roll_back(&pending, with_context(&error, &message)));
                }
                Some(temporary_path)
            } else {
                None
            };
            pending.push(PendingRename {
                index,
                original_source: entry.source.clone(),
                temporary_path,
                target: entry.target.clone(),
            });
        }
        Ok(pending)
    }
}

impl PendingRename {
    /// Path that holds the file.
    fn current_path(&self) -> &Path {
        self.temporary_path.as_deref().unwrap_or(&self.original_source)
    }

    /// Move a staged file back to its original source path without replacing anything there.
    ///
    /// Returns an error naming both paths when the file cannot go back, for example because its path is taken.
    fn restore(&self) -> io::Result<()> {
        let Some(temporary_path) = &self.temporary_path else {
            return Ok(());
        };
        let error = match safe_rename(temporary_path, &self.original_source, OverwritePolicy::Skip) {
            Ok(RenameOutcome::Renamed | RenameOutcome::CaseRenamed | RenameOutcome::Unchanged) => return Ok(()),
            Ok(RenameOutcome::SkippedExisting) => io::Error::new(io::ErrorKind::AlreadyExists, "the path is taken"),
            Err(error) => error,
        };
        let message = format!(
            "Could not restore {} from {}",
            self.original_source.display(),
            temporary_path.display()
        );
        Err(with_context(&error, &message))
    }

    /// The record of this file at its temporary path, or `None` when it was not staged.
    fn stranded(&self) -> Option<StrandedFile> {
        Some(StrandedFile {
            source: self.original_source.clone(),
            temporary_path: self.temporary_path.clone()?,
        })
    }
}

impl SourceLookup {
    /// Index the active batch sources by inode on Unix or normalized file name elsewhere.
    fn from_active_entries(
        entries: &[BatchRenameEntry],
        source_metadata: &[fs::Metadata],
        active_indices: &[usize],
    ) -> Self {
        #[cfg(unix)]
        {
            let _ = entries;
            let mut by_inode: HashMap<(u64, u64), Vec<usize>> = HashMap::with_capacity(active_indices.len());
            for &index in active_indices {
                if let Some(metadata) = source_metadata.get(index) {
                    by_inode
                        .entry((metadata.dev(), metadata.ino()))
                        .or_default()
                        .push(index);
                }
            }
            Self { by_inode }
        }
        #[cfg(not(unix))]
        {
            let _ = source_metadata;
            let mut by_name: HashMap<String, Vec<usize>> = HashMap::with_capacity(active_indices.len());
            for &index in active_indices {
                if let Some(entry) = entries.get(index)
                    && let Some(key) = file_name_key(&entry.source)
                {
                    by_name.entry(key).or_default().push(index);
                }
            }
            Self { by_name }
        }
    }

    /// Return the active batch entry indices whose source occupies the same directory entry as `target`.
    fn vacating_indices(
        &self,
        entries: &[BatchRenameEntry],
        target: &Path,
        target_metadata: &fs::Metadata,
    ) -> Vec<usize> {
        self.vacating_indices_with(entries, target, target_metadata, paths_refer_to_same_entry)
    }

    /// Return the active batch entry indices matching `target` according to `same_entry`.
    fn vacating_indices_with(
        &self,
        entries: &[BatchRenameEntry],
        target: &Path,
        target_metadata: &fs::Metadata,
        same_entry: impl Fn(&Path, &Path) -> bool,
    ) -> Vec<usize> {
        #[cfg(unix)]
        let candidates = self.by_inode.get(&(target_metadata.dev(), target_metadata.ino()));
        #[cfg(not(unix))]
        let candidates = {
            let _ = target_metadata;
            file_name_key(target).and_then(|key| self.by_name.get(&key))
        };

        candidates
            .into_iter()
            .flatten()
            .copied()
            .filter(|&candidate_index| {
                entries
                    .get(candidate_index)
                    .is_some_and(|candidate| same_entry(&candidate.source, target))
            })
            .collect()
    }
}

/// Propagate skipped targets backward until every entry targeting an unvacated source is also skipped.
fn propagate_blocked_targets(
    entries: &[BatchRenameEntry],
    active_indices: &[usize],
    vacating_sources: &HashMap<usize, Vec<usize>>,
    planned_set: &mut HashSet<usize>,
    outcomes: &mut [Option<BatchRenameOutcome>],
) {
    loop {
        let mut progressed = false;
        for &index in active_indices {
            if !planned_set.contains(&index) {
                continue;
            }
            if let Some(vacators) = vacating_sources.get(&index)
                && !vacators.iter().any(|vacator| planned_set.contains(vacator))
            {
                planned_set.remove(&index);
                if let Some(entry) = entries.get(index)
                    && let Some(slot) = outcomes.get_mut(index)
                {
                    *slot = Some(entry.outcome(BatchRenameStatus::SkippedExisting));
                }
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
}

/// Normalized lowercase file name key used to bucket candidate sources on non-Unix platforms.
#[cfg(not(unix))]
fn file_name_key(path: &Path) -> Option<String> {
    let name = path.file_name()?;
    Some(into_nfc(name.to_string_lossy().into_owned()).to_lowercase())
}

/// Move staged files back to their original source paths in reverse order.
///
/// A restore never replaces another file, so a file that cannot go back stays at its temporary path.
/// Returns `cause`, the error that led to the rollback, extended with every restore that failed.
fn roll_back(pending: &[PendingRename], cause: io::Error) -> BatchRenameError {
    let mut failures: Vec<String> = Vec::new();
    let mut stranded: Vec<StrandedFile> = Vec::new();
    for item in pending.iter().rev() {
        if let Err(error) = item.restore() {
            failures.push(error.to_string());
            stranded.extend(item.stranded());
        }
    }
    let error = if failures.is_empty() {
        cause
    } else {
        io::Error::new(cause.kind(), format!("{cause}. {}", failures.join(". ")))
    };
    BatchRenameError {
        error,
        completed: Vec::new(),
        stranded,
    }
}

/// Return an error of the same kind whose message starts with `message`.
fn with_context(error: &io::Error, message: &str) -> io::Error {
    io::Error::new(error.kind(), format!("{message}: {error}"))
}

/// Normalized case-folded comparison key for matching source and target paths within one batch.
fn path_key(path: &Path) -> String {
    into_nfc(path.to_string_lossy().into_owned()).to_lowercase()
}

#[cfg(test)]
mod test_batch_renamer {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn swaps_two_files_in_a_cycle_without_data_loss() {
        let dir = TempDir::new().unwrap();
        let first = dir.path().join("a.txt");
        let second = dir.path().join("b.txt");
        fs::write(&first, "from-a").unwrap();
        fs::write(&second, "from-b").unwrap();

        let entries = vec![
            BatchRenameEntry::new(first.clone(), second.clone()),
            BatchRenameEntry::new(second.clone(), first.clone()),
        ];
        let outcomes = BatchRenamer::new(OverwritePolicy::Skip).execute(&entries).unwrap();

        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|item| item.status == BatchRenameStatus::Renamed));
        assert_eq!(fs::read_to_string(&first).unwrap(), "from-b");
        assert_eq!(fs::read_to_string(&second).unwrap(), "from-a");
    }

    #[test]
    fn executes_rename_chain_in_any_order() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let c = dir.path().join("c.txt");
        fs::write(&a, "one").unwrap();
        fs::write(&b, "two").unwrap();

        // Listed forward (a -> b before b -> c), which would fail without staging.
        let entries = vec![
            BatchRenameEntry::new(a.clone(), b.clone()),
            BatchRenameEntry::new(b.clone(), c.clone()),
        ];
        let outcomes = BatchRenamer::new(OverwritePolicy::Skip).execute(&entries).unwrap();

        assert!(outcomes.iter().all(|item| item.status == BatchRenameStatus::Renamed));
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&b).unwrap(), "one");
        assert_eq!(fs::read_to_string(&c).unwrap(), "two");
    }

    #[test]
    fn rejects_two_entries_with_the_same_target_before_moving_anything() {
        for policy in [OverwritePolicy::Skip, OverwritePolicy::Error] {
            let dir = TempDir::new().unwrap();
            let a = dir.path().join("a.txt");
            let b = dir.path().join("b.txt");
            let c = dir.path().join("c.txt");
            let x = dir.path().join("x.txt");
            fs::write(&a, "A").unwrap();
            fs::write(&b, "B").unwrap();
            fs::write(&x, "X").unwrap();

            let entries = vec![
                BatchRenameEntry::new(a.clone(), b.clone()),
                BatchRenameEntry::new(x.clone(), c.clone()),
                BatchRenameEntry::new(b.clone(), c.clone()),
            ];
            let error = BatchRenamer::new(policy)
                .execute(&entries)
                .expect_err("two entries with the same target should fail");

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(error.completed, Vec::new());
            assert_eq!(fs::read_to_string(&a).unwrap(), "A");
            assert_eq!(fs::read_to_string(&b).unwrap(), "B");
            assert_eq!(fs::read_to_string(&x).unwrap(), "X");
            assert!(!c.exists());
        }
    }

    #[test]
    fn rolls_back_earlier_staged_entries_when_a_later_source_is_missing() {
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("a.txt");
        let missing = dir.path().join("missing.txt");
        let target_a = dir.path().join("a_new.txt");
        let target_missing = dir.path().join("m_new.txt");
        fs::write(&existing, "intact").unwrap();

        let entries = vec![
            BatchRenameEntry::new(existing.clone(), target_a),
            BatchRenameEntry::new(missing, target_missing),
        ];
        let err = BatchRenamer::new(OverwritePolicy::Skip)
            .execute(&entries)
            .expect_err("missing source should fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "intact");
    }

    #[test]
    fn missing_source_returns_not_found_even_when_skip_target_exists() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.txt");
        let existing_target = dir.path().join("existing.txt");
        fs::write(&existing_target, "keep").unwrap();

        let entries = vec![BatchRenameEntry::new(missing, existing_target.clone())];
        let error = BatchRenamer::new(OverwritePolicy::Skip)
            .execute(&entries)
            .expect_err("missing source must return NotFound even when target exists under Skip");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(&existing_target).unwrap(), "keep");
    }

    #[test]
    fn propagates_skip_backward_across_blocked_chain_without_stranding_files() {
        for reverse in [false, true] {
            let dir = TempDir::new().unwrap();
            let x = dir.path().join("x.txt");
            let a = dir.path().join("a.txt");
            let b = dir.path().join("b.txt");
            let c = dir.path().join("c.txt");
            let free_source = dir.path().join("free.txt");
            let free_target = dir.path().join("moved.txt");
            fs::write(&x, "X").unwrap();
            fs::write(&a, "A").unwrap();
            fs::write(&b, "B").unwrap();
            fs::write(&c, "C").unwrap();
            fs::write(&free_source, "FREE").unwrap();

            let mut entries = vec![
                BatchRenameEntry::new(x.clone(), a.clone()),
                BatchRenameEntry::new(a.clone(), b.clone()),
                BatchRenameEntry::new(b.clone(), c.clone()),
                BatchRenameEntry::new(free_source.clone(), free_target.clone()),
            ];
            if reverse {
                entries.reverse();
            }

            let outcomes = BatchRenamer::new(OverwritePolicy::Skip)
                .execute(&entries)
                .expect("blocked chain under Skip must not fail or strand staged files");

            assert_eq!(outcomes.len(), 4);
            let skipped_count = outcomes
                .iter()
                .filter(|outcome| outcome.status == BatchRenameStatus::SkippedExisting)
                .count();
            let renamed_count = outcomes
                .iter()
                .filter(|outcome| outcome.status == BatchRenameStatus::Renamed)
                .count();
            assert_eq!(skipped_count, 3);
            assert_eq!(renamed_count, 1);
            assert_eq!(fs::read_to_string(&x).unwrap(), "X");
            assert_eq!(fs::read_to_string(&a).unwrap(), "A");
            assert_eq!(fs::read_to_string(&b).unwrap(), "B");
            assert_eq!(fs::read_to_string(&c).unwrap(), "C");
            assert!(!free_source.exists());
            assert_eq!(fs::read_to_string(&free_target).unwrap(), "FREE");

            let mut names: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, vec!["a.txt", "b.txt", "c.txt", "moved.txt", "x.txt"]);
        }
    }

    #[test]
    fn detects_distinct_existing_target_sharing_folded_key_before_staging() {
        let dir = TempDir::new().unwrap();
        let probe_file = dir.path().join("Photo.JPG");
        let lower_target = dir.path().join("Photo.jpg");
        fs::write(&probe_file, "source").unwrap();
        let probe_metadata = fs::symlink_metadata(&probe_file).unwrap();

        // Even when two paths share a folded key and candidate bucket,
        // `vacating_indices_with` only treats the target as vacated
        // when `same_entry` confirms it is the same directory entry.
        let synthetic_entries = vec![BatchRenameEntry::new(probe_file.clone(), lower_target.clone())];
        let lookup = SourceLookup::from_active_entries(&synthetic_entries, std::slice::from_ref(&probe_metadata), &[0]);
        assert_eq!(
            lookup.vacating_indices_with(&synthetic_entries, &lower_target, &probe_metadata, |_, _| false),
            Vec::<usize>::new()
        );
        assert_eq!(
            lookup.vacating_indices_with(&synthetic_entries, &lower_target, &probe_metadata, |_, _| true),
            vec![0]
        );

        if !crate::file_handling::directory_is_case_sensitive(dir.path()).unwrap() {
            return;
        }

        fs::write(&lower_target, "existing-target").unwrap();
        let other_source = dir.path().join("other.txt");
        let other_target = dir.path().join("other2.txt");
        fs::write(&other_source, "other").unwrap();

        let entries = vec![
            BatchRenameEntry::new(other_source.clone(), other_target.clone()),
            BatchRenameEntry::new(probe_file.clone(), lower_target.clone()),
        ];
        let error = BatchRenamer::new(OverwritePolicy::Error)
            .execute(&entries)
            .expect_err("distinct existing file must fail under Error");

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            error.completed.is_empty(),
            "collision must be caught before staging or committing other entries: {:?}",
            error.completed
        );
        assert_eq!(fs::read_to_string(&other_source).unwrap(), "other");
        assert!(!other_target.exists());
        assert_eq!(fs::read_to_string(&probe_file).unwrap(), "source");
        assert_eq!(fs::read_to_string(&lower_target).unwrap(), "existing-target");
    }
}

#[cfg(test)]
mod test_batch_plan {
    use super::*;
    use crate::test_support::TempTree;

    /// Entries that rename each `(source, target)` pair of names in `tree`.
    fn entries(tree: &TempTree, names: &[(&str, &str)]) -> Vec<BatchRenameEntry> {
        names
            .iter()
            .map(|(source, target)| BatchRenameEntry::new(tree.join(source), tree.join(target)))
            .collect()
    }

    /// Statuses of the outcomes, in order.
    fn statuses(outcomes: &[BatchRenameOutcome]) -> Vec<BatchRenameStatus> {
        outcomes.iter().map(|outcome| outcome.status).collect()
    }

    #[test]
    fn only_sources_that_are_targets_of_other_entries_are_staged() {
        let tree = TempTree::with_entries(&["a", "b", "x", "y", "free", "Case", "taken"]);
        let entries = entries(
            &tree,
            &[
                ("a", "b"),
                ("b", "c"),
                ("x", "y"),
                ("y", "x"),
                ("free", "taken"),
                ("Case", "case"),
            ],
        );

        let plan = BatchRenamer::new(OverwritePolicy::Overwrite).prepare(&entries).unwrap();

        assert_eq!(plan.planned, [0, 1, 2, 3, 4, 5]);
        assert_eq!(plan.colliding, HashSet::from([1, 2, 3]));
    }

    #[test]
    fn plan_reports_what_execute_does_without_renaming() {
        let names = [
            ("nested/a", "nested/b"),
            ("nested/b", "nested/c"),
            ("same", "same"),
            ("blocked", "taken"),
            ("chained", "blocked"),
            ("Case", "case"),
        ];
        for policy in [OverwritePolicy::Skip, OverwritePolicy::Overwrite] {
            let tree = TempTree::with_entries(&["nested/a", "nested/b", "same", "blocked", "taken", "chained", "Case"]);
            let before = tree.snapshot();
            let entries = entries(&tree, &names);
            let renamer = BatchRenamer::new(policy);

            let planned = renamer.plan(&entries).unwrap();
            assert_eq!(tree.snapshot(), before);
            let executed = renamer.execute(&entries).unwrap();

            assert_eq!(planned, executed, "{policy:?}");
            let blocked = if policy == OverwritePolicy::Skip {
                BatchRenameStatus::SkippedExisting
            } else {
                BatchRenameStatus::Renamed
            };
            let moved = BatchRenameStatus::Renamed;
            assert_eq!(
                statuses(&executed),
                [moved, moved, BatchRenameStatus::Unchanged, blocked, blocked, moved]
            );
        }
    }

    #[test]
    fn overwrite_swaps_and_chains_keep_every_file() {
        let tree = TempTree::new();
        for name in ["a", "b", "c", "x", "y"] {
            tree.file_with(name, name);
        }
        let entries = entries(&tree, &[("a", "b"), ("b", "c"), ("c", "d"), ("x", "y"), ("y", "x")]);

        BatchRenamer::new(OverwritePolicy::Overwrite).execute(&entries).unwrap();

        assert_eq!(tree.snapshot(), ["b: a", "c: b", "d: c", "x: y", "y: x"]);
    }

    #[test]
    fn a_stranded_file_has_the_suffix_of_the_tool() {
        let tree = TempTree::with_entries(&["a", "b"]);
        let entries = entries(&tree, &[("a", "b"), ("b", "missing/c")]);

        let error = BatchRenamer::new(OverwritePolicy::Skip)
            .with_temporary_suffix("tool-tmp")
            .execute(&entries)
            .unwrap_err();

        assert_eq!(
            error.stranded,
            [StrandedFile {
                source: tree.join("b"),
                temporary_path: tree.join("b.tool-tmp")
            }]
        );
    }
}

#[cfg(test)]
mod test_batch_rename_error_and_rollback {
    use std::error::Error;

    use super::*;
    use crate::test_support::TempTree;
    use tempfile::TempDir;

    #[test]
    fn error_display_and_source_reflect_completed_entries() {
        let plain = BatchRenameError::from(io::Error::new(io::ErrorKind::NotFound, "missing source"));
        assert_eq!(plain.to_string(), "missing source");
        assert!(plain.source().is_some());

        let partial = BatchRenameError {
            error: io::Error::new(io::ErrorKind::PermissionDenied, "commit failed"),
            completed: vec![BatchRenameOutcome {
                source: PathBuf::from("a.txt"),
                target: PathBuf::from("b.txt"),
                status: BatchRenameStatus::Renamed,
            }],
            stranded: Vec::new(),
        };
        assert_eq!(partial.to_string(), "commit failed after renaming 1 entries");
        assert!(partial.source().is_some());
    }

    #[test]
    fn restore_staged_moves_back_and_rejects_occupied_original_path() {
        let dir = TempDir::new().unwrap();
        let original = dir.path().join("original.txt");
        let temporary = dir.path().join("staged.tmp");
        fs::write(&temporary, "staged-data").unwrap();

        let item = PendingRename {
            index: 0,
            original_source: original.clone(),
            temporary_path: Some(temporary.clone()),
            target: dir.path().join("target.txt"),
        };
        item.restore().unwrap();
        assert_eq!(fs::read_to_string(&original).unwrap(), "staged-data");
        assert!(!temporary.exists());

        fs::write(&temporary, "second-staged").unwrap();
        let err = item.restore().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&original).unwrap(), "staged-data");
        assert_eq!(fs::read_to_string(&temporary).unwrap(), "second-staged");
    }

    #[test]
    fn rollback_staged_restores_remaining_entries() {
        let dir = TempDir::new().unwrap();
        let first_source = dir.path().join("first.txt");
        let first_temp = dir.path().join("first.tmp");
        let second_source = dir.path().join("second.txt");
        let second_temp = dir.path().join("second.tmp");
        fs::write(&first_temp, "one").unwrap();
        fs::write(&second_temp, "two").unwrap();

        let staged = vec![
            PendingRename {
                index: 0,
                original_source: first_source.clone(),
                temporary_path: Some(first_temp.clone()),
                target: dir.path().join("first_out.txt"),
            },
            PendingRename {
                index: 1,
                original_source: second_source.clone(),
                temporary_path: Some(second_temp.clone()),
                target: dir.path().join("second_out.txt"),
            },
        ];

        let error = roll_back(&staged, io::Error::new(io::ErrorKind::NotFound, "cause"));
        assert_eq!(
            (error.kind(), error.to_string()),
            (io::ErrorKind::NotFound, "cause".to_string())
        );
        assert_eq!(fs::read_to_string(&first_source).unwrap(), "one");
        assert_eq!(fs::read_to_string(&second_source).unwrap(), "two");
        assert!(!first_temp.exists());
        assert!(!second_temp.exists());
    }

    #[test]
    fn a_failed_chain_names_the_file_that_could_not_be_restored() {
        let tree = TempTree::new();
        let first = tree.file_with("a.txt", "A");
        let second = tree.file_with("b.txt", "B");
        let other = tree.file_with("nested/other.txt", "other");
        let entries = vec![
            BatchRenameEntry::new(first, second.clone()),
            BatchRenameEntry::new(second.clone(), tree.join("no_such_dir/c.txt")),
            BatchRenameEntry::new(other.clone(), tree.join("nested/renamed.txt")),
        ];

        let error = BatchRenamer::new(OverwritePolicy::Skip).execute(&entries).unwrap_err();

        // The first entry already took the place of the second, which stays at its temporary path.
        let stranded = tree.join("b.txt.batch-rename-tmp");
        assert_eq!(fs::read_to_string(&second).unwrap(), "A");
        assert_eq!(fs::read_to_string(&stranded).unwrap(), "B");
        assert_eq!(fs::read_to_string(&other).unwrap(), "other");
        assert_eq!(error.completed.len(), 1);
        let message = error.to_string();
        assert!(message.contains(&stranded.display().to_string()), "{message}");
        assert!(message.contains(&second.display().to_string()), "{message}");
        assert_eq!(
            error.stranded,
            [StrandedFile {
                source: second,
                temporary_path: stranded
            }]
        );
    }

    /// Simulate an input disappearing after planning but before staging.
    #[test]
    fn a_failed_staging_rename_restores_previously_staged_input() {
        let tree = TempTree::new();
        let first = tree.file_with("first.txt", "first input");
        let missing = tree.join("missing.txt");
        let before = tree.snapshot();
        let entries = [
            BatchRenameEntry::new(first.clone(), missing.clone()),
            BatchRenameEntry::new(missing, first),
        ];

        let error = BatchRenamer::new(OverwritePolicy::Overwrite)
            .stage_entries(&entries, &[0, 1], &HashSet::from([0, 1]))
            .err()
            .expect("staging a missing file should fail");

        assert!(error.to_string().contains("Failed to stage"), "{error}");
        assert_eq!(error.stranded, []);
        assert_eq!(tree.snapshot(), before);
    }

    #[test]
    fn a_file_that_cannot_go_back_does_not_stop_the_rollback() {
        let tree = TempTree::new();
        let make_item = |index: usize, name: &str| PendingRename {
            index,
            original_source: tree.join(name),
            temporary_path: Some(tree.file_with(&format!("{name}.tmp"), name)),
            target: tree.file_with(&format!("{name}.target"), "taken"),
        };
        let staged = [make_item(0, "one"), make_item(1, "two"), make_item(2, "three")];
        // The target of every entry is taken, so each one goes back, which fails for the first.
        tree.file_with("one", "occupied");

        let mut outcomes = vec![None; 3];
        let error = BatchRenamer::new(OverwritePolicy::Skip)
            .commit_entries(&staged, &mut outcomes)
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(error.to_string().matches("one.tmp").count(), 1, "{error}");
        assert!(tree.exists("one.tmp"));
        assert_eq!(
            error.stranded,
            [StrandedFile {
                source: tree.join("one"),
                temporary_path: tree.join("one.tmp")
            }]
        );
        assert!(tree.exists("two") && tree.exists("three"));
        assert!(!tree.exists("two.tmp") && !tree.exists("three.tmp"));
    }

    #[test]
    fn commit_failure_reports_only_renamed_entries_and_rolls_back_remaining() {
        let dir = TempDir::new().unwrap();
        let unchanged = dir.path().join("same.txt");
        let moved_source = dir.path().join("first.txt");
        let moved_target = dir.path().join("first_renamed.txt");
        let failing_source = dir.path().join("second.txt");
        let missing_dir_target = dir.path().join("no_such_dir").join("second.txt");
        fs::write(&unchanged, "same").unwrap();
        fs::write(&moved_source, "first").unwrap();
        fs::write(&failing_source, "second").unwrap();

        let entries = vec![
            BatchRenameEntry::new(unchanged.clone(), unchanged.clone()),
            BatchRenameEntry::new(moved_source.clone(), moved_target.clone()),
            BatchRenameEntry::new(failing_source.clone(), missing_dir_target),
        ];

        let error = BatchRenamer::new(OverwritePolicy::Skip)
            .execute(&entries)
            .expect_err("missing target parent directory must fail commit");

        assert_eq!(error.completed.len(), 1);
        assert_eq!(error.completed.first().unwrap().source, moved_source);
        assert_eq!(error.completed.first().unwrap().target, moved_target);
        assert_eq!(error.completed.first().unwrap().status, BatchRenameStatus::Renamed);
        assert_eq!(fs::read_to_string(&moved_target).unwrap(), "first");
        assert_eq!(fs::read_to_string(&failing_source).unwrap(), "second");
        assert_eq!(fs::read_to_string(&unchanged).unwrap(), "same");
    }
}

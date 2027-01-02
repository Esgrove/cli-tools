//! Updating the filefind index after other tools move, rename, remove, or copy files.
//!
//! cli-tools tools record what they did as [`PathChange`] values and apply them with an [`IndexUpdater`],
//! so the index follows their changes immediately instead of waiting for the daemon,
//! which only notices them through the USN journal on NTFS drives or the next rescan elsewhere.
//!
//! A move or a removal only changes entries that are already indexed.
//! A created file adds an entry when the roots and exclude rules of the daemon include its path.
//! Every change is idempotent, so a change the daemon already applied is reported as not indexed.
//! A removal of a path that exists on disk again also changes nothing, since the daemon may have indexed the new file.

mod removal_probe;
mod root_resolver;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use cli_tools_common::{PathChange, file_reference, system_time_to_unix_seconds};

use crate::config::UserConfig;
use crate::database::{Database, DatabaseWriteSession};
use crate::scope::{IndexScope, path_to_utf8};
use crate::types::FileEntry;

pub(crate) use removal_probe::RemovalProbe;
use root_resolver::RootResolver;

/// Applies completed file system changes to the filefind index database.
pub struct IndexUpdater {
    /// The opened index database.
    database: Arc<Database>,
    /// Shared root and exclusion policy from `[daemon]`.
    scope: IndexScope,
}

/// Counts of what applying a batch of changes did to the index.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexUpdateReport {
    /// Changes that moved indexed entries to their new paths.
    pub moved: usize,
    /// Changes that removed indexed entries, including moves out of the indexed paths.
    pub removed: usize,
    /// Changes that added an entry or updated the size and time of an existing one.
    pub added: usize,
    /// Changes that left the index as it was,
    /// since their path is not indexed or the index already holds what they report.
    pub not_indexed: usize,
    /// Changes that failed, each described with its path and error.
    pub errors: Vec<String>,
}

/// Matched database row paired with the stored path key that resolved to it.
struct IndexedEntryMatch {
    /// Stored path key in the index database.
    stored_path: String,
    /// Matching file or directory row.
    entry: crate::types::FileEntry,
}

/// The result of applying one change to the index.
struct AppliedChange {
    /// What the change did to the index.
    outcome: ChangeOutcome,
    /// The change spelled with the stored paths, when it moved or removed an indexed directory.
    stored_directory_change: Option<PathChange>,
}

/// A path split at its last separator.
struct SeparatorSplit<'path> {
    /// The path before the last separator.
    directory: &'path str,
    /// The last separator and the name after it.
    remainder: &'path str,
}

/// What applying one change did to the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeOutcome {
    /// Indexed entries moved to the new path.
    Moved,
    /// Indexed entries were removed.
    Removed,
    /// An entry was added or updated.
    Added,
    /// The path is not indexed, or its entry is up to date, so nothing changed.
    NotIndexed,
    /// The removed path exists on disk again, so its entries stay.
    ExistsAgain,
    /// The index already holds the moved directory, and the old path is another directory whose entries stay.
    AlreadyMoved,
}

impl IndexUpdater {
    /// Open the index from the filefind user config.
    ///
    /// Returns `None` when the index database does not exist, for example when filefind is not used.
    ///
    /// # Errors
    /// Returns an error if an existing config file cannot be read, or the existing database cannot be opened.
    pub fn open_default() -> Result<Option<Self>> {
        Self::open_with_config(&UserConfig::load_strict()?)
    }

    /// Open the index database and the indexed paths named by `config`.
    ///
    /// Returns `None` when the index database does not exist.
    ///
    /// # Errors
    /// Returns an error if the existing database cannot be opened.
    pub fn open_with_config(config: &UserConfig) -> Result<Option<Self>> {
        let database_path = config.database_path();
        if !database_path.is_file() {
            return Ok(None);
        }
        let database = Database::open(&database_path)
            .with_context(|| format!("Failed to open the filefind index: {}", database_path.display()))?;
        Ok(Some(Self {
            database: Arc::new(database),
            scope: IndexScope::from_daemon_config(&config.daemon),
        }))
    }

    /// Create an updater backed by an already open shared [`Database`] handle and [`IndexScope`].
    #[must_use]
    pub const fn from_shared_database(database: Arc<Database>, scope: IndexScope) -> Self {
        Self { database, scope }
    }

    /// Open an updater targeting an explicit `database_path` and [`IndexScope`].
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened.
    pub fn open_at(database_path: &Path, scope: IndexScope) -> Result<Self> {
        let database = Database::open(database_path)
            .with_context(|| format!("Failed to open the filefind index: {}", database_path.display()))?;
        Ok(Self {
            database: Arc::new(database),
            scope,
        })
    }

    /// The opened index database.
    #[must_use]
    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Apply `changes` in order, continuing past failed changes.
    ///
    /// Relative paths are resolved against the current directory,
    /// since the index stores absolute paths.
    #[must_use]
    pub fn apply(&self, changes: &[PathChange]) -> IndexUpdateReport {
        let session = match self.database.begin_write_session() {
            Ok(session) => session,
            Err(error) => {
                let mut report = IndexUpdateReport::default();
                report.errors.push(format!("Failed to begin the index update: {error}"));
                return report;
            }
        };
        let mut report = self.apply_in_session(&session, changes);
        if let Err(error) = session.commit() {
            report
                .errors
                .push(format!("Failed to commit the index update: {error}"));
            report.moved = 0;
            report.removed = 0;
            report.added = 0;
        }
        report
    }

    /// Apply `changes` in order inside an existing [`DatabaseWriteSession`].
    #[must_use]
    pub(crate) fn apply_in_session(&self, session: &DatabaseWriteSession, changes: &[PathChange]) -> IndexUpdateReport {
        self.apply_in_session_reporting_directories(session, changes, &mut RemovalProbe::default(), &mut Vec::new())
    }

    /// Apply `changes` in order inside an existing [`DatabaseWriteSession`],
    /// appending every directory change to `directory_changes` for callers that cache directory paths.
    ///
    /// A change that moved or removed an indexed directory is appended with the paths the index stores,
    /// which can differ from the reported paths in letter case, trailing separators, and aliased roots.
    /// Any other change reported as a directory change is appended as it was reported,
    /// except the removal of a directory that exists again, and a move that the index already holds
    /// while another directory took the old path.
    /// `removal_probe` finds the first of these, and is shared by the batches of one drain.
    #[must_use]
    pub(crate) fn apply_in_session_reporting_directories(
        &self,
        session: &DatabaseWriteSession,
        changes: &[PathChange],
        removal_probe: &mut RemovalProbe,
        directory_changes: &mut Vec<PathChange>,
    ) -> IndexUpdateReport {
        let mut report = IndexUpdateReport::default();
        let resolver = self.root_resolver(session);
        for change in changes {
            let stored_directory_change = match self.apply_change(session, change, &resolver, removal_probe) {
                Ok(applied) => {
                    match applied.outcome {
                        ChangeOutcome::Moved => report.moved += 1,
                        ChangeOutcome::Removed => report.removed += 1,
                        ChangeOutcome::Added => report.added += 1,
                        ChangeOutcome::NotIndexed => report.not_indexed += 1,
                        ChangeOutcome::ExistsAgain | ChangeOutcome::AlreadyMoved => {
                            report.not_indexed += 1;
                            continue;
                        }
                    }
                    applied.stored_directory_change
                }
                Err(error) => {
                    report.errors.push(format!("{}: {error:#}", change.source().display()));
                    None
                }
            };
            if let Some(directory_change) = stored_directory_change {
                directory_changes.push(directory_change);
            } else if matches!(
                change,
                PathChange::Moved { is_directory: true, .. } | PathChange::Removed { is_directory: true, .. }
            ) {
                directory_changes.push(change.clone());
            }
        }
        report
    }

    /// Apply a simultaneous batch of file moves (such as staged swaps or chains) in one transaction.
    ///
    /// Resolves aliased roots and destination scope up front, snapshots all indexed source rows before mutating,
    /// and never inserts unindexed sources.
    #[must_use]
    pub fn apply_simultaneous_file_moves(&self, changes: &[PathChange]) -> IndexUpdateReport {
        if changes.is_empty() {
            return IndexUpdateReport::default();
        }
        let session = match self.database.begin_write_session() {
            Ok(session) => session,
            Err(error) => {
                let mut report = IndexUpdateReport::default();
                report.errors.push(format!("Failed to begin the index update: {error}"));
                return report;
            }
        };
        let mut report = self.apply_simultaneous_file_moves_in_session(&session, changes);
        if let Err(error) = session.commit() {
            report
                .errors
                .push(format!("Failed to commit the index update: {error}"));
            report.moved = 0;
            report.removed = 0;
            report.added = 0;
        }
        report
    }

    /// Apply a simultaneous batch of file moves inside an existing [`DatabaseWriteSession`].
    #[must_use]
    pub(crate) fn apply_simultaneous_file_moves_in_session(
        &self,
        session: &DatabaseWriteSession,
        changes: &[PathChange],
    ) -> IndexUpdateReport {
        let mut report = IndexUpdateReport::default();
        if changes.is_empty() {
            return report;
        }
        let resolver = self.root_resolver(session);

        let mut resolved_moves = Vec::with_capacity(changes.len());
        for change in changes {
            let PathChange::Moved {
                from,
                to,
                is_directory: false,
            } = change
            else {
                report.errors.push(format!(
                    "{}: Simultaneous file move batch only accepts file moves",
                    change.source().display()
                ));
                return report;
            };

            let from_abs = match absolute_path_string(from) {
                Ok(path) => path,
                Err(error) => {
                    report.errors.push(format!("{}: {error:#}", from.display()));
                    return report;
                }
            };
            let to_abs = match absolute_path_string(to) {
                Ok(path) => path,
                Err(error) => {
                    report.errors.push(format!("{}: {error:#}", to.display()));
                    return report;
                }
            };

            let resolved_from = match Self::find_indexed_entry(session, &from_abs, &resolver) {
                Ok(Some(matched)) => matched.stored_path,
                Ok(None) => resolver.resolve_destination(&from_abs),
                Err(error) => {
                    report.errors.push(format!("{}: {error:#}", from.display()));
                    return report;
                }
            };
            let destination = resolver.resolve_destination(&to_abs);
            let in_scope = self.is_indexed_location(session, &destination);
            let resolved_to = if in_scope {
                match Self::stored_destination_spelling(session, &from_abs, &resolved_from, &to_abs, destination) {
                    Ok(path) => path,
                    Err(error) => {
                        report.errors.push(format!("{}: {error:#}", to.display()));
                        return report;
                    }
                }
            } else {
                destination
            };
            let new_name = crate::scope::extract_entry_name(&resolved_to).to_string();
            let (new_path, mft_reference) = if in_scope {
                let reference = if session.is_on_ntfs_volume(&resolved_to) {
                    file_reference(Path::new(&resolved_to))
                } else {
                    None
                };
                (Some(resolved_to), reference)
            } else {
                (None, None)
            };

            if mft_reference.is_none()
                && let Some(ref dest) = new_path
                && simultaneous_move_already_observed_on_disk(session, &resolved_from, from, dest, to)
            {
                report.not_indexed += 1;
                continue;
            }

            resolved_moves.push(crate::SimultaneousFileMove {
                old_path: resolved_from,
                new_path,
                new_name,
                mft_reference,
            });
        }

        match session.reconcile_simultaneous_file_moves(&resolved_moves) {
            Ok(counts) => {
                report.moved = counts.moved;
                report.removed = counts.removed;
                report.not_indexed += counts.not_indexed;
            }
            Err(error) => report.errors.push(format!("{error:#}")),
        }
        report
    }

    /// Collect deduplicated volume mount points and configured roots in stored spelling.
    fn collect_stored_roots(&self, session: &DatabaseWriteSession) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        for root in &self.scope.roots {
            if !root.is_empty() && seen.insert(root.clone()) {
                roots.push(root.clone());
            }
        }
        for volume in session.volumes() {
            if !volume.mount_point.is_empty() && seen.insert(volume.mount_point.clone()) {
                roots.push(volume.mount_point.clone());
            }
        }
        roots
    }

    /// Create the resolver for one batch of changes over the stored roots.
    fn root_resolver(&self, session: &DatabaseWriteSession) -> RootResolver {
        RootResolver::new(self.collect_stored_roots(session))
    }

    /// Apply one change to the index.
    fn apply_change(
        &self,
        session: &DatabaseWriteSession,
        change: &PathChange,
        resolver: &RootResolver,
        removal_probe: &mut RemovalProbe,
    ) -> Result<AppliedChange> {
        match change {
            PathChange::Moved { from, to, is_directory } => self.apply_move(
                session,
                &absolute_path_string(from)?,
                &absolute_path_string(to)?,
                *is_directory,
                resolver,
            ),
            PathChange::Removed { path, is_directory } => Self::apply_removal(
                session,
                &absolute_path_string(path)?,
                *is_directory,
                resolver,
                removal_probe,
            ),
            PathChange::Created {
                path,
                is_directory,
                size,
                modified,
            } => {
                let created = FileEntry {
                    size: *size,
                    modified_time: *modified,
                    ..FileEntry::new(0, String::new(), absolute_path_string(path)?, *is_directory)
                };
                self.apply_creation(session, created, resolver)
            }
        }
    }

    /// Move the indexed entry at `from`, and everything under it for a directory, to `to`.
    fn apply_move(
        &self,
        session: &DatabaseWriteSession,
        from: &str,
        to: &str,
        is_directory_hint: bool,
        resolver: &RootResolver,
    ) -> Result<AppliedChange> {
        let (resolved_from, is_directory) = if let Some(matched) = Self::find_indexed_entry(session, from, resolver)? {
            (matched.stored_path, is_directory_hint || matched.entry.is_directory)
        } else if is_directory_hint && let Some(path) = Self::find_indexed_subtree(session, from, resolver)? {
            (path, true)
        } else {
            return Ok(ChangeOutcome::NotIndexed.into());
        };

        let destination = resolver.resolve_destination(to);
        if !self.is_indexed_location(session, &destination) {
            if is_directory {
                session.delete_files_under_path(&resolved_from)?;
                return Ok(AppliedChange {
                    outcome: ChangeOutcome::Removed,
                    stored_directory_change: Some(PathChange::moved_directory(resolved_from, destination)),
                });
            }
            session.delete_file_by_path(&resolved_from)?;
            return Ok(ChangeOutcome::Removed.into());
        }
        let resolved_to = Self::stored_destination_spelling(session, from, &resolved_from, to, destination)?;

        let new_name = crate::scope::extract_entry_name(&resolved_to).to_string();
        // A rename keeps the file reference and a copy to the destination gets a new one,
        // so entries on an NTFS volume take the reference they have on disk after the move.
        let reads_references = session.is_on_ntfs_volume(&resolved_to);
        if is_directory {
            if directory_move_already_observed(session, &resolved_from, Path::new(from), &resolved_to, Path::new(to)) {
                return Ok(ChangeOutcome::AlreadyMoved.into());
            }
            let outcome =
                session.reconcile_moved_directory_in_scope(&resolved_from, &resolved_to, &new_name, &self.scope)?;
            if outcome.moved > 0 && reads_references {
                session.refresh_mft_references_under_path(&resolved_to, |path| file_reference(Path::new(path)))?;
            }
            if outcome.moved == 0 && outcome.pruned == 0 {
                return Ok(ChangeOutcome::NotIndexed.into());
            }
            return Ok(AppliedChange {
                outcome: if outcome.moved > 0 {
                    ChangeOutcome::Moved
                } else {
                    ChangeOutcome::Removed
                },
                stored_directory_change: Some(PathChange::moved_directory(resolved_from, resolved_to)),
            });
        }
        let reference = if reads_references {
            file_reference(Path::new(&resolved_to))
        } else {
            None
        };
        if file_move_already_observed(
            session,
            &resolved_from,
            Path::new(from),
            &resolved_to,
            Path::new(to),
            reference,
        ) {
            return Ok(ChangeOutcome::NotIndexed.into());
        }
        Self::remove_differently_spelled_destination(session, &resolved_from, &resolved_to)?;
        if session.reconcile_moved_file(&resolved_from, &resolved_to, &new_name, true, reference)? {
            Ok(ChangeOutcome::Moved.into())
        } else {
            Ok(ChangeOutcome::NotIndexed.into())
        }
    }

    /// Add or update the entry of `created`, whose path is as the tool reported it, when its path belongs in the index.
    fn apply_creation(
        &self,
        session: &DatabaseWriteSession,
        mut created: FileEntry,
        resolver: &RootResolver,
    ) -> Result<AppliedChange> {
        let reported = std::mem::take(&mut created.full_path);
        let previous = Self::find_indexed_entry(session, &reported, resolver)?.map(|matched| matched.entry);
        let path = if let Some(entry) = &previous {
            entry.full_path.clone()
        } else {
            let destination = resolver.resolve_destination(&reported);
            Self::stored_destination_spelling(session, "", "", &reported, destination)?
        };
        let Some(volume) = session.volume_for_path(&path) else {
            return Ok(ChangeOutcome::NotIndexed.into());
        };
        if !self.scope.is_included(&path, Some(&volume.mount_point)) {
            return Ok(ChangeOutcome::NotIndexed.into());
        }
        if session.is_on_ntfs_volume(&path) {
            // The journal finds entries by their reference, and an entry that is already gone again has none.
            created.mft_reference = file_reference(Path::new(&path));
            if created.mft_reference.is_none() {
                return Ok(ChangeOutcome::NotIndexed.into());
            }
        }
        if let Some(entry) = previous {
            let seconds = |time: Option<SystemTime>| time.map(system_time_to_unix_seconds);
            let is_current = entry.is_directory == created.is_directory
                && entry.mft_reference == created.mft_reference
                && (created.is_directory
                    || (entry.size == created.size && seconds(entry.modified_time) == seconds(created.modified_time)));
            if is_current {
                return Ok(ChangeOutcome::NotIndexed.into());
            }
            created.created_time = entry.created_time;
            created.parent_id = entry.parent_id;
        }
        created.volume_id = volume.volume_id;
        created.name = crate::scope::extract_entry_name(&path).to_string();
        created.full_path = path;
        session.insert_file(&created)?;
        Ok(ChangeOutcome::Added.into())
    }

    /// Check whether `path` is on an indexed volume, inside configured roots, and not excluded.
    fn is_indexed_location(&self, session: &DatabaseWriteSession, path: &str) -> bool {
        let Some(volume) = session.volume_for_path(path) else {
            return false;
        };
        self.scope.is_included(path, Some(&volume.mount_point))
    }

    /// Remove the indexed entry at `path`, and everything under it for a directory, unless the path exists again.
    ///
    /// The old children of a directory that exists again stay until the next scan.
    fn apply_removal(
        session: &DatabaseWriteSession,
        path: &str,
        is_directory: bool,
        resolver: &RootResolver,
        removal_probe: &mut RemovalProbe,
    ) -> Result<AppliedChange> {
        if let Some(matched) = Self::find_indexed_entry(session, path, resolver)? {
            let is_directory = is_directory || matched.entry.is_directory;
            if removal_probe.exists_again(matched.entry.volume_id, Path::new(path), is_directory) {
                return Ok(ChangeOutcome::ExistsAgain.into());
            }
            if is_directory {
                if session.delete_files_under_path(&matched.stored_path)? > 0 {
                    return Ok(AppliedChange::removed_directory(matched.stored_path));
                }
            } else if session.delete_file_by_path(&matched.stored_path)? {
                return Ok(ChangeOutcome::Removed.into());
            }
            return Ok(ChangeOutcome::NotIndexed.into());
        }

        if is_directory && let Some(resolved_path) = Self::find_indexed_subtree(session, path, resolver)? {
            if let Some(volume) = session.volume_for_path(&resolved_path)
                && removal_probe.exists_again(volume.volume_id, Path::new(path), is_directory)
            {
                return Ok(ChangeOutcome::ExistsAgain.into());
            }
            if session.delete_files_under_path(&resolved_path)? > 0 {
                return Ok(AppliedChange::removed_directory(resolved_path));
            }
        }

        Ok(ChangeOutcome::NotIndexed.into())
    }

    /// Look up `path` directly in the index, falling back to aliased stored roots when absent.
    ///
    /// On Windows a path spelled with different letter case also matches its one indexed spelling.
    fn find_indexed_entry(
        session: &DatabaseWriteSession,
        path: &str,
        resolver: &RootResolver,
    ) -> Result<Option<IndexedEntryMatch>> {
        if let Some(entry) = session.get_file_by_path(path)? {
            return Ok(Some(IndexedEntryMatch {
                stored_path: path.to_string(),
                entry,
            }));
        }
        if cfg!(windows)
            && let Some(entry) = session.get_file_by_path_ignoring_case(path)?
        {
            return Ok(Some(IndexedEntryMatch {
                stored_path: entry.full_path.clone(),
                entry,
            }));
        }

        let candidates = resolver.alias_candidates(path);
        let mut cursor = 0;
        while let Some(first) = candidates.get(cursor) {
            let depth = first.relative_depth;
            let mut depth_matches = Vec::new();
            while let Some(candidate) = candidates.get(cursor)
                && candidate.relative_depth == depth
            {
                if let Some(entry) = session.get_file_by_path(&candidate.mapped_path)? {
                    depth_matches.push(IndexedEntryMatch {
                        stored_path: candidate.mapped_path.clone(),
                        entry,
                    });
                }
                cursor += 1;
            }
            if depth_matches.len() == 1 {
                return Ok(depth_matches.into_iter().next());
            }
            if depth_matches.len() > 1 {
                return Ok(None);
            }
        }

        Ok(None)
    }

    /// Find `path` or an unambiguous aliased root spelling that has indexed descendants.
    ///
    /// On Windows a directory spelled with different letter case also matches the one spelling its descendants share.
    fn find_indexed_subtree(
        session: &DatabaseWriteSession,
        path: &str,
        resolver: &RootResolver,
    ) -> Result<Option<String>> {
        if session.has_entries_under_path(path)? {
            return Ok(Some(path.to_string()));
        }
        if cfg!(windows)
            && let Some(stored_path) = session.unique_subtree_spelling_ignoring_case(path)?
        {
            return Ok(Some(stored_path));
        }

        let candidates = resolver.alias_candidates(path);
        let mut cursor = 0;
        while let Some(first) = candidates.get(cursor) {
            let depth = first.relative_depth;
            let mut depth_matches = Vec::new();
            while let Some(candidate) = candidates.get(cursor)
                && candidate.relative_depth == depth
            {
                if session.has_entries_under_path(&candidate.mapped_path)? {
                    depth_matches.push(candidate.mapped_path.clone());
                }
                cursor += 1;
            }
            if depth_matches.len() == 1 {
                return Ok(depth_matches.into_iter().next());
            }
            if depth_matches.len() > 1 {
                return Ok(None);
            }
        }

        Ok(None)
    }

    /// Spell the directories of `destination` the way the index stores them.
    ///
    /// Windows paths ignore letter case, so a tool can report a directory in another case than the index holds.
    /// An entry stored under the reported spelling would be missed by every later update of its directory,
    /// which compare the stored paths exactly.
    /// A move inside one directory keeps the stored directory of the source entry.
    /// Any other move takes the spelling of the nearest directory above `destination` that the index knows.
    /// The final name is kept as the tool reported it, and other platforms keep `destination` unchanged.
    fn stored_destination_spelling(
        session: &DatabaseWriteSession,
        from: &str,
        resolved_from: &str,
        to: &str,
        destination: String,
    ) -> Result<String> {
        if !cfg!(windows) {
            return Ok(destination);
        }
        if let Some(reported_source) = split_last_separator(from)
            && let Some(reported_destination) = split_last_separator(to)
            && reported_source.directory == reported_destination.directory
            && let Some(stored_source) = split_last_separator(resolved_from)
        {
            return Ok(format!("{}{}", stored_source.directory, reported_destination.remainder));
        }

        Ok(session.spell_stored_directories(&destination)?.unwrap_or(destination))
    }

    /// Remove the entry indexed under another letter case of `destination`, when it names the same file on disk.
    ///
    /// A file moved over an existing file takes the place of that file's entry.
    /// On Windows the existing entry can be spelled differently from the reported destination,
    /// and it would stay behind as a second entry for the one file.
    /// The source entry itself is left alone, since a rename that only changes letter case finds it here.
    fn remove_differently_spelled_destination(
        session: &DatabaseWriteSession,
        resolved_from: &str,
        destination: &str,
    ) -> Result<()> {
        if !cfg!(windows) || session.get_file_by_path(destination)?.is_some() {
            return Ok(());
        }
        if let Some(entry) = session.get_file_by_path_ignoring_case(destination)?
            && entry.full_path != resolved_from
            && !entry.is_directory
            && cli_tools_common::paths_refer_to_same_entry(Path::new(&entry.full_path), Path::new(destination))
        {
            session.delete_file_by_path(&entry.full_path)?;
        }
        Ok(())
    }
}

impl AppliedChange {
    /// The removal of the indexed directory stored at `stored_path`.
    fn removed_directory(stored_path: String) -> Self {
        Self {
            outcome: ChangeOutcome::Removed,
            stored_directory_change: Some(PathChange::removed_directory(stored_path)),
        }
    }
}

impl From<ChangeOutcome> for AppliedChange {
    fn from(outcome: ChangeOutcome) -> Self {
        Self {
            outcome,
            stored_directory_change: None,
        }
    }
}

/// Apply `changes` to the user's filefind index, when there is one, and return the warnings to show.
///
/// Tools call this once after a run.
/// It returns no warnings when there are no changes or no index,
/// and index problems never fail the tool, they only come back as warnings.
#[must_use]
pub fn update_default_index(changes: &[PathChange]) -> Vec<String> {
    if changes.is_empty() {
        return Vec::new();
    }
    match UserConfig::load_strict() {
        Ok(config) => update_index_with_config(&config, changes),
        Err(error) => vec![format!("{error:#}")],
    }
}

/// Apply a simultaneous batch of file moves to the user's filefind index, when there is one,
/// and return the warnings to show.
#[must_use]
pub fn update_default_index_simultaneous_file_moves(changes: &[PathChange]) -> Vec<String> {
    if changes.is_empty() {
        return Vec::new();
    }
    match IndexUpdater::open_default() {
        Ok(Some(updater)) => updater.apply_simultaneous_file_moves(changes).errors,
        Ok(None) => Vec::new(),
        Err(error) => vec![format!("{error:#}")],
    }
}

/// Resolve `path` against the current directory and return it as a valid UTF-8 index key.
///
/// Trailing separators are dropped, since no index key ends in one.
/// A drive, share, or file system root keeps its separator, which is part of its name.
pub(crate) fn absolute_path_string(path: &Path) -> Result<String> {
    let absolute: PathBuf = std::path::absolute(path)
        .with_context(|| format!("Failed to resolve the absolute path of {}", path.display()))?;
    let key = path_to_utf8(&absolute)?;
    if absolute.parent().is_none() {
        return Ok(key.to_string());
    }
    Ok(key.trim_end_matches(std::path::is_separator).to_string())
}

/// Split `path` at its last separator into the directory before it and the remainder that starts with it.
fn split_last_separator(path: &str) -> Option<SeparatorSplit<'_>> {
    let offset = path.rfind(['\\', '/'])?;
    Some(SeparatorSplit {
        directory: path.get(..offset)?,
        remainder: path.get(offset..)?,
    })
}

/// Return whether an ordinary queued file move `old_key -> new_key` was already observed in the index
/// and the source path was reused by a distinct file on disk.
fn file_move_already_observed(
    session: &DatabaseWriteSession,
    old_key: &str,
    old_disk_path: &Path,
    new_key: &str,
    new_disk_path: &Path,
    dest_mft_reference: Option<u64>,
) -> bool {
    if old_key == new_key {
        return false;
    }
    let Ok(Some(old_row)) = session.get_file_by_path(old_key) else {
        return false;
    };
    let Ok(Some(new_row)) = session.get_file_by_path(new_key) else {
        return false;
    };
    let is_file = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_dir());
    let is_source_reused =
        || is_file(old_disk_path) && !cli_tools_common::paths_refer_to_same_entry(old_disk_path, new_disk_path);
    if let Some(dest_ref) = dest_mft_reference
        && new_row.mft_reference == Some(dest_ref)
        && old_row.mft_reference != Some(dest_ref)
    {
        // A source row without a reference can be the moved file itself, as after a move from a share.
        return old_row.mft_reference.is_some() || is_source_reused();
    }
    is_source_reused() && is_file(new_disk_path) && stored_row_matches_disk(&new_row, new_disk_path) == Some(true)
}

/// Return whether a queued directory move was already observed while a distinct directory now exists at `old_disk_path`.
fn directory_move_already_observed(
    session: &DatabaseWriteSession,
    old_key: &str,
    old_disk_path: &Path,
    new_key: &str,
    new_disk_path: &Path,
) -> bool {
    if old_key == new_key {
        return false;
    }
    let Ok(Some(_)) = session.get_file_by_path(new_key) else {
        return false;
    };
    let old_live = std::fs::symlink_metadata(old_disk_path).is_ok_and(|meta| meta.is_dir());
    let new_live = std::fs::symlink_metadata(new_disk_path).is_ok_and(|meta| meta.is_dir());
    old_live && new_live && !cli_tools_common::paths_refer_to_same_entry(old_disk_path, new_disk_path)
}

/// Return whether both `old_path` and `new_path` already match the final files on disk
/// while differing from the pre-move assignment,
/// proving the daemon already observed a non-NTFS swap or chain step.
fn simultaneous_move_already_observed_on_disk(
    session: &DatabaseWriteSession,
    old_key: &str,
    old_disk_path: &Path,
    new_key: &str,
    new_disk_path: &Path,
) -> bool {
    let Ok(Some(old_row)) = session.get_file_by_path(old_key) else {
        return false;
    };
    let Ok(Some(new_row)) = session.get_file_by_path(new_key) else {
        return false;
    };
    stored_row_matches_disk(&old_row, old_disk_path) == Some(true)
        && stored_row_matches_disk(&new_row, new_disk_path) == Some(true)
        && stored_row_matches_disk(&old_row, new_disk_path) == Some(false)
}

/// Compare an indexed [`FileEntry`]'s size and optional modification timestamp against `path` on disk.
fn stored_row_matches_disk(row: &crate::types::FileEntry, path: &Path) -> Option<bool> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return Some(false);
    }
    if row.size != meta.len() {
        return Some(false);
    }
    if let Some(expected_mtime) = row.modified_time {
        let expected_secs = expected_mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        let disk_secs = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        if expected_secs != disk_secs {
            return Some(false);
        }
    }
    Some(true)
}

/// Apply `changes` to the index named by `config` and return the warnings to show.
fn update_index_with_config(config: &UserConfig, changes: &[PathChange]) -> Vec<String> {
    match IndexUpdater::open_with_config(config) {
        Ok(Some(updater)) => updater.apply(changes).errors,
        Ok(None) => Vec::new(),
        Err(error) => vec![format!("{error:#}")],
    }
}

#[cfg(test)]
mod test_absolute_path_string {
    use super::*;

    #[test]
    fn resolves_relative_paths_against_the_current_directory() {
        let expected = std::env::current_dir().unwrap().join("dir").join("file.txt");

        assert_eq!(
            absolute_path_string(&Path::new("dir").join("file.txt")).unwrap(),
            expected.to_string_lossy()
        );
    }

    #[test]
    #[cfg(windows)]
    fn uses_backslashes_like_the_index() {
        assert_eq!(
            absolute_path_string(Path::new("C:/data/file.txt")).unwrap(),
            r"C:\data\file.txt"
        );
        assert_eq!(
            absolute_path_string(Path::new(r"C:\data\.\file.txt")).unwrap(),
            r"C:\data\file.txt"
        );
    }

    #[test]
    #[cfg(windows)]
    fn drops_trailing_separators_except_on_a_drive_or_share_root() {
        assert_eq!(
            absolute_path_string(Path::new(r"C:\data\show\")).unwrap(),
            r"C:\data\show"
        );
        assert_eq!(
            absolute_path_string(Path::new("C:/data/show//")).unwrap(),
            r"C:\data\show"
        );
        assert_eq!(absolute_path_string(Path::new(r"C:\")).unwrap(), r"C:\");
        assert_eq!(absolute_path_string(Path::new("C:/")).unwrap(), r"C:\");
        assert_eq!(
            absolute_path_string(Path::new(r"\\server\share\")).unwrap(),
            r"\\server\share\"
        );
        assert_eq!(
            absolute_path_string(Path::new(r"\\server\share\show\")).unwrap(),
            r"\\server\share\show"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn keeps_absolute_unix_paths() {
        assert_eq!(
            absolute_path_string(Path::new("/data/file.txt")).unwrap(),
            "/data/file.txt"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn drops_trailing_slashes_except_on_the_root() {
        assert_eq!(absolute_path_string(Path::new("/data/show/")).unwrap(), "/data/show");
        assert_eq!(absolute_path_string(Path::new("/")).unwrap(), "/");
    }
}

#[cfg(test)]
mod test_index_updater {
    use std::ffi::OsString;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(windows)]
    use std::os::windows::ffi::OsStringExt;

    use tempfile::TempDir;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// A temporary index with an indexed root directory and the matching filefind config.
    struct TestIndex {
        temp: TempDir,
        config: UserConfig,
    }

    impl TestIndex {
        /// Create an index whose volume and configured root is the `indexed` directory of a temporary tree.
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            fs::create_dir_all(temp.path().join("indexed")).unwrap();
            fs::create_dir_all(temp.path().join("outside")).unwrap();
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(temp.path().join("filefind.db"));
            config.daemon.paths = vec![temp.path().join("indexed").to_string_lossy().to_string()];
            let index = Self { temp, config };
            let database = index.open_database();
            database
                .upsert_volume(&IndexedVolume {
                    id: None,
                    serial_number: "INDEX-UPDATES".into(),
                    label: None,
                    mount_point: index.temp.path().to_string_lossy().to_string(),
                    volume_type: VolumeType::Local,
                    is_online: true,
                    last_scan_time: None,
                    last_usn: None,
                })
                .unwrap();
            index
        }

        fn open_database(&self) -> Database {
            crate::test_support::fixture_database(&self.config)
        }

        /// Join a relative path written with forward slashes using the platform separator.
        fn path(&self, relative: &str) -> PathBuf {
            relative
                .split('/')
                .filter(|component| !component.is_empty())
                .fold(self.temp.path().to_path_buf(), |path, component| path.join(component))
        }

        fn path_string(&self, relative: &str) -> String {
            self.path(relative).to_string_lossy().to_string()
        }

        /// Index the given relative paths, marking those ending in a slash as directories.
        fn index(&self, entries: &[&str]) {
            let database = self.open_database();
            let volume_id = database
                .get_volume_id_for_path(&self.path_string("indexed"))
                .unwrap()
                .unwrap();
            for entry in entries {
                let is_directory = entry.ends_with('/');
                let full_path = self.path_string(entry.trim_end_matches('/'));
                let name = Path::new(&full_path).file_name().unwrap().to_string_lossy().to_string();
                database
                    .insert_file(&FileEntry {
                        id: None,
                        volume_id,
                        parent_id: None,
                        name,
                        full_path,
                        is_directory,
                        size: 7,
                        created_time: None,
                        modified_time: None,
                        mft_reference: Some(42),
                    })
                    .unwrap();
            }
        }

        /// The indexed paths relative to the temporary root, with forward slashes, sorted.
        fn indexed(&self) -> Vec<String> {
            let root = self.temp.path().to_string_lossy().to_string();
            let mut paths: Vec<String> = self
                .open_database()
                .search_by_path("", 1000)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    entry
                        .full_path
                        .strip_prefix(&root)
                        .unwrap()
                        .trim_start_matches(['/', '\\'])
                        .replace('\\', "/")
                })
                .collect();
            paths.sort();
            paths
        }

        fn updater(&self) -> IndexUpdater {
            crate::test_support::fixture_updater(&self.config)
        }
    }

    #[test]
    fn a_failed_change_in_a_batch_keeps_the_changes_before_and_after_it() {
        let index = TestIndex::new();
        index.index(&["indexed/a.txt", "indexed/b.txt"]);

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("indexed/a.txt"), index.path("indexed/a2.txt")),
            PathChange::moved_file(non_utf8_path(&index.path("indexed")), index.path("indexed/c.txt")),
            PathChange::moved_file(index.path("indexed/b.txt"), index.path("indexed/b2.txt")),
        ]);

        assert_eq!(report.moved, 2);
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(index.indexed(), vec!["indexed/a2.txt", "indexed/b2.txt"]);
    }

    #[test]
    fn dependent_moves_in_one_batch_apply_in_order() {
        let index = TestIndex::new();
        index.index(&["indexed/a.txt"]);

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("indexed/a.txt"), index.path("indexed/b.txt")),
            PathChange::moved_file(index.path("indexed/b.txt"), index.path("indexed/c.txt")),
            PathChange::moved_file(index.path("indexed/c.txt"), index.path("indexed/d.txt")),
        ]);

        assert_eq!(report.moved, 3);
        assert_eq!(index.indexed(), vec!["indexed/d.txt"]);
    }

    /// A path under `parent` whose file name is not valid UTF-8, which the index cannot store.
    fn non_utf8_path(parent: &Path) -> PathBuf {
        #[cfg(windows)]
        let name = OsString::from_wide(&[0xD800, u16::from(b'x')]);
        #[cfg(unix)]
        let name = OsString::from_vec(vec![0xFF, b'x']);
        parent.join(name)
    }

    #[test]
    fn update_with_config_applies_the_changes_without_warnings() {
        let index = TestIndex::new();
        index.index(&["indexed/a.txt"]);

        let warnings = update_index_with_config(
            &index.config,
            &[PathChange::moved_file(
                index.path("indexed/a.txt"),
                index.path("indexed/b.txt"),
            )],
        );

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(index.indexed(), vec!["indexed/b.txt"]);
    }

    #[test]
    #[cfg(windows)]
    fn a_change_spelled_with_different_case_updates_the_indexed_entry() {
        let index = TestIndex::new();
        index.index(&["indexed/x.txt"]);
        fs::write(index.path("indexed/y.txt"), "moved").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("INDEXED/X.TXT"),
            index.path("INDEXED/y.txt"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/y.txt"]);
    }

    #[test]
    #[cfg(windows)]
    fn a_directory_move_spelled_with_different_case_moves_the_subtree() {
        let index = TestIndex::new();
        index.index(&["indexed/show/", "indexed/show/episode.mkv"]);
        fs::create_dir_all(index.path("indexed/series")).unwrap();

        let report = index.updater().apply(&[PathChange::moved_directory(
            index.path("INDEXED/SHOW"),
            index.path("INDEXED/series"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/series", "indexed/series/episode.mkv"]);
    }

    /// The path of `relative` spelled entirely in lowercase, drive letter and temporary directory included.
    #[cfg(windows)]
    fn lowercase_path(index: &TestIndex, relative: &str) -> PathBuf {
        PathBuf::from(index.path_string(relative).to_lowercase())
    }

    #[test]
    #[cfg(windows)]
    fn a_move_to_another_directory_takes_the_stored_spelling_of_its_ancestors() {
        let index = TestIndex::new();
        index.index(&["indexed/Shows/", "indexed/Shows/x.txt", "indexed/Films/keep.txt"]);
        fs::create_dir_all(index.path("indexed/Films")).unwrap();
        fs::write(index.path("indexed/Films/Y.txt"), "moved").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            lowercase_path(&index, "indexed/Shows/x.txt"),
            lowercase_path(&index, "indexed/Films").join("Y.txt"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(
            index.indexed(),
            vec!["indexed/Films/Y.txt", "indexed/Films/keep.txt", "indexed/Shows"]
        );
    }

    #[test]
    #[cfg(windows)]
    fn a_move_into_an_unindexed_directory_takes_the_stored_spelling_above_it() {
        let index = TestIndex::new();
        index.index(&["indexed/Shows/x.txt"]);
        fs::create_dir_all(index.path("indexed/Shows/Season 1")).unwrap();
        fs::write(index.path("indexed/Shows/Season 1/x.txt"), "moved").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            lowercase_path(&index, "indexed/Shows/x.txt"),
            lowercase_path(&index, "indexed/Shows").join("Season 1").join("x.txt"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/Shows/Season 1/x.txt"]);
    }

    #[test]
    #[cfg(windows)]
    fn a_directory_removed_after_a_differently_spelled_move_takes_the_moved_file() {
        let index = TestIndex::new();
        index.index(&["indexed/show/", "indexed/show/x.txt"]);

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("INDEXED/SHOW/X.TXT"), index.path("INDEXED/SHOW/y.txt")),
            PathChange::removed_directory(index.path("indexed/show")),
        ]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(index.indexed(), Vec::<String>::new());
    }

    #[test]
    #[cfg(windows)]
    fn a_differently_spelled_directory_without_its_own_entry_is_removed_and_moved() {
        let index = TestIndex::new();
        index.index(&[
            "indexed/Show/episode.mkv",
            "indexed/Show/Extras/clip.mkv",
            "indexed/Film/film.mkv",
        ]);
        fs::create_dir_all(index.path("indexed/Movie")).unwrap();

        let report = index.updater().apply(&[
            PathChange::removed_directory(index.path("INDEXED/SHOW")),
            PathChange::moved_directory(index.path("INDEXED/FILM"), index.path("INDEXED/Movie")),
        ]);

        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/Movie/film.mkv"]);
    }

    #[test]
    #[cfg(windows)]
    fn a_move_over_a_differently_spelled_entry_replaces_it() {
        let index = TestIndex::new();
        index.index(&["indexed/a.mkv", "indexed/B.mkv"]);
        fs::write(index.path("indexed/b.mkv"), "moved").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/a.mkv"),
            index.path("indexed/b.mkv"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/b.mkv"]);
    }

    #[test]
    #[cfg(windows)]
    fn a_case_only_rename_takes_the_new_spelling() {
        let index = TestIndex::new();
        index.index(&["indexed/clip.mkv"]);
        fs::write(index.path("indexed/CLIP.mkv"), "renamed").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/clip.mkv"),
            index.path("indexed/CLIP.mkv"),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/CLIP.mkv"]);
    }

    /// `path` with a trailing separator, the way a shell completes a directory name.
    fn with_trailing_separator(path: &Path) -> PathBuf {
        let mut spelling = path.as_os_str().to_os_string();
        spelling.push(std::path::MAIN_SEPARATOR_STR);
        PathBuf::from(spelling)
    }

    #[test]
    fn a_directory_removal_with_a_trailing_separator_removes_the_subtree() {
        let index = TestIndex::new();
        index.index(&["indexed/show/", "indexed/show/episode.mkv", "indexed/keep.txt"]);

        let report = index
            .updater()
            .apply(&[PathChange::removed_directory(with_trailing_separator(
                &index.path("indexed/show"),
            ))]);

        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/keep.txt"]);
    }

    #[test]
    fn a_directory_move_with_trailing_separators_moves_the_subtree() {
        let index = TestIndex::new();
        index.index(&["indexed/show/episode.mkv"]);
        fs::create_dir_all(index.path("indexed/series")).unwrap();

        let report = index.updater().apply(&[PathChange::moved_directory(
            with_trailing_separator(&index.path("indexed/show")),
            with_trailing_separator(&index.path("indexed/series")),
        )]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/series/episode.mkv"]);
    }

    #[test]
    fn update_without_an_index_has_no_warnings() {
        let temp = TempDir::new().unwrap();
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(temp.path().join("missing.db"));

        let warnings = update_index_with_config(&config, &[PathChange::removed_file(temp.path().join("a.txt"))]);

        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!temp.path().join("missing.db").exists());
    }

    #[test]
    fn update_with_an_unreadable_index_returns_a_warning() {
        let temp = TempDir::new().unwrap();
        let database_path = temp.path().join("filefind.db");
        fs::write(&database_path, "not a database").unwrap();
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(database_path);

        let warnings = update_index_with_config(&config, &[PathChange::removed_file(temp.path().join("a.txt"))]);

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("filefind index"), "{warnings:?}");
    }

    #[test]
    fn update_default_index_with_no_changes_does_nothing() {
        assert_eq!(update_default_index(&[]), Vec::<String>::new());
    }

    #[test]
    fn missing_index_database_opens_as_none() {
        let temp = TempDir::new().unwrap();
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(temp.path().join("missing.db"));

        assert!(IndexUpdater::open_with_config(&config).unwrap().is_none());
        assert!(!temp.path().join("missing.db").exists());
    }

    #[test]
    fn moved_file_keeps_its_entry_under_the_new_path() {
        let index = TestIndex::new();
        index.index(&["indexed/a/", "indexed/a/video.mkv", "indexed/b/"]);

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/a/video.mkv"),
            index.path("indexed/b/Video.Renamed.mkv"),
        )]);

        assert_eq!(report.moved, 1);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            index.indexed(),
            vec!["indexed/a", "indexed/b", "indexed/b/Video.Renamed.mkv"]
        );
        let entry = index
            .open_database()
            .get_file_by_path(&index.path_string("indexed/b/Video.Renamed.mkv"))
            .unwrap()
            .unwrap();
        assert_eq!(entry.name, "Video.Renamed.mkv");
        assert_eq!(entry.size, 7);
        assert_eq!(
            entry.mft_reference, None,
            "a moved file may have a different MFT reference"
        );
    }

    #[test]
    fn moved_directory_moves_everything_under_it() {
        let index = TestIndex::new();
        index.index(&[
            "indexed/old/",
            "indexed/old/a.txt",
            "indexed/old/sub/",
            "indexed/old/sub/b.txt",
            "indexed/oldx.txt",
        ]);

        let report = index.updater().apply(&[PathChange::moved_directory(
            index.path("indexed/old"),
            index.path("indexed/new"),
        )]);

        assert_eq!(report.moved, 1);
        assert_eq!(
            index.indexed(),
            vec![
                "indexed/new",
                "indexed/new/a.txt",
                "indexed/new/sub",
                "indexed/new/sub/b.txt",
                "indexed/oldx.txt"
            ]
        );
    }

    #[test]
    fn moved_file_replaces_a_stale_entry_at_the_destination() {
        let index = TestIndex::new();
        index.index(&["indexed/new.txt", "indexed/old.txt"]);

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/old.txt"),
            index.path("indexed/new.txt"),
        )]);

        assert_eq!(report.moved, 1);
        assert_eq!(index.indexed(), vec!["indexed/new.txt"]);
    }

    #[test]
    fn moved_directory_replaces_stale_entries_at_the_destination() {
        let index = TestIndex::new();
        index.index(&[
            "indexed/new/",
            "indexed/new/stale.txt",
            "indexed/old/",
            "indexed/old/a.txt",
        ]);

        let report = index.updater().apply(&[PathChange::moved_directory(
            index.path("indexed/old"),
            index.path("indexed/new"),
        )]);

        assert_eq!(report.moved, 1);
        assert_eq!(index.indexed(), vec!["indexed/new", "indexed/new/a.txt"]);
    }

    #[test]
    fn removed_file_and_directory_leave_the_index() {
        let index = TestIndex::new();
        index.index(&[
            "indexed/gone.txt",
            "indexed/dir/",
            "indexed/dir/a.txt",
            "indexed/dir/sub/b.txt",
            "indexed/kept.txt",
        ]);

        let report = index.updater().apply(&[
            PathChange::removed_file(index.path("indexed/gone.txt")),
            PathChange::removed_directory(index.path("indexed/dir")),
        ]);

        assert_eq!(report.removed, 2);
        assert_eq!(index.indexed(), vec!["indexed/kept.txt"]);
    }

    #[test]
    fn a_removed_path_that_exists_again_keeps_its_entries() {
        let index = TestIndex::new();
        index.index(&["indexed/video.mp4", "indexed/show/", "indexed/show/one.mkv"]);
        fs::write(index.path("indexed/video.mp4"), "converted").unwrap();
        fs::create_dir(index.path("indexed/show")).unwrap();
        fs::write(index.path("indexed/show/one.mkv"), "new").unwrap();

        let report = index.updater().apply(&[
            PathChange::removed_file(index.path("indexed/video.mp4")),
            PathChange::removed_directory(index.path("indexed/show")),
        ]);

        assert_eq!((report.removed, report.not_indexed), (0, 2), "{report:?}");
        assert_eq!(
            index.indexed(),
            vec!["indexed/show", "indexed/show/one.mkv", "indexed/video.mp4"]
        );
    }

    #[test]
    fn a_removed_path_that_exists_as_another_kind_leaves_the_index() {
        let index = TestIndex::new();
        index.index(&["indexed/name", "indexed/dir/", "indexed/dir/a.txt"]);
        fs::create_dir(index.path("indexed/name")).unwrap();
        fs::write(index.path("indexed/dir"), "a file").unwrap();

        let report = index.updater().apply(&[
            PathChange::removed_file(index.path("indexed/name")),
            PathChange::removed_directory(index.path("indexed/dir")),
        ]);

        assert_eq!(report.removed, 2);
        assert_eq!(index.indexed(), Vec::<String>::new());
    }

    #[test]
    fn a_file_moved_over_a_removed_path_takes_its_place() {
        let index = TestIndex::new();
        index.index(&["indexed/video.mp4", "indexed/video.tmp"]);
        fs::write(index.path("indexed/video.mp4"), "converted").unwrap();

        let report = index.updater().apply(&[
            PathChange::removed_file(index.path("indexed/video.mp4")),
            PathChange::moved_file(index.path("indexed/video.tmp"), index.path("indexed/video.mp4")),
        ]);

        assert_eq!(report.moved, 1, "{report:?}");
        assert_eq!(index.indexed(), vec!["indexed/video.mp4"]);
    }

    #[test]
    fn a_moved_file_already_at_its_destination_leaves_its_old_path() {
        let index = TestIndex::new();
        index.index(&["indexed/old.txt", "indexed/new.txt"]);
        fs::write(index.path("indexed/new.txt"), "7 bytes").unwrap();

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/old.txt"),
            index.path("indexed/new.txt"),
        )]);

        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(index.indexed(), vec!["indexed/new.txt"]);
    }

    #[test]
    fn a_source_directory_created_again_after_a_move_keeps_its_entry() {
        let index = TestIndex::new();
        index.index(&["indexed/from/", "indexed/from/a.txt", "indexed/from/b.txt"]);
        fs::create_dir(index.path("indexed/from")).unwrap();

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("indexed/from/a.txt"), index.path("indexed/to/a.txt")),
            PathChange::moved_file(index.path("indexed/from/b.txt"), index.path("indexed/to/b.txt")),
            PathChange::removed_directory(index.path("indexed/from")),
        ]);

        assert_eq!((report.moved, report.removed), (2, 0), "{report:?}");
        assert_eq!(
            index.indexed(),
            vec!["indexed/from", "indexed/to/a.txt", "indexed/to/b.txt"]
        );
    }

    #[test]
    fn removed_directory_reported_as_a_file_still_removes_its_subtree() {
        let index = TestIndex::new();
        index.index(&["indexed/dir/", "indexed/dir/a.txt"]);

        let report = index
            .updater()
            .apply(&[PathChange::removed_file(index.path("indexed/dir"))]);

        assert_eq!(report.removed, 1);
        assert_eq!(index.indexed(), Vec::<String>::new());
    }

    #[test]
    fn move_out_of_the_indexed_paths_removes_the_entries() {
        let index = TestIndex::new();
        index.index(&["indexed/file.txt", "indexed/dir/", "indexed/dir/a.txt"]);

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("indexed/file.txt"), index.path("outside/file.txt")),
            PathChange::moved_directory(index.path("indexed/dir"), index.path("outside/dir")),
        ]);

        assert_eq!(report.removed, 2);
        assert_eq!(index.indexed(), Vec::<String>::new());
    }

    #[test]
    fn already_applied_and_unindexed_changes_are_not_indexed() {
        let index = TestIndex::new();
        index.index(&["indexed/new.txt"]);

        let report = index.updater().apply(&[
            PathChange::moved_file(index.path("indexed/old.txt"), index.path("indexed/new.txt")),
            PathChange::moved_file(index.path("outside/x.txt"), index.path("indexed/x.txt")),
            PathChange::removed_file(index.path("indexed/never.txt")),
            PathChange::removed_directory(index.path("indexed/never")),
        ]);

        assert_eq!(report.not_indexed, 4);
        assert_eq!(report.moved + report.removed, 0);
        assert_eq!(
            index.indexed(),
            vec!["indexed/new.txt"],
            "unindexed files are not added"
        );
    }

    #[test]
    fn applying_the_same_changes_twice_changes_nothing_the_second_time() {
        let index = TestIndex::new();
        index.index(&["indexed/a.txt", "indexed/dir/", "indexed/dir/b.txt", "indexed/gone.txt"]);
        let changes = [
            PathChange::moved_file(index.path("indexed/a.txt"), index.path("indexed/A renamed.txt")),
            PathChange::moved_directory(index.path("indexed/dir"), index.path("indexed/directory")),
            PathChange::removed_file(index.path("indexed/gone.txt")),
        ];
        let updater = index.updater();

        let first = updater.apply(&changes);
        let after_first = index.indexed();
        let second = updater.apply(&changes);

        assert_eq!((first.moved, first.removed), (2, 1));
        assert_eq!(second.not_indexed, 3);
        assert_eq!(index.indexed(), after_first);
        assert_eq!(
            after_first,
            vec!["indexed/A renamed.txt", "indexed/directory", "indexed/directory/b.txt"]
        );
    }

    #[test]
    fn empty_index_roots_accept_any_indexed_volume() {
        let mut index = TestIndex::new();
        index.config.daemon.paths.clear();
        index.index(&["indexed/file.txt"]);

        let report = index.updater().apply(&[PathChange::moved_file(
            index.path("indexed/file.txt"),
            index.path("outside/file.txt"),
        )]);

        assert_eq!(report.moved, 1);
        assert_eq!(index.indexed(), vec!["outside/file.txt"]);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod test_aliased_index_roots {
    use std::fs;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// Temporary workspace with a physical directory and a symlink alias pointing to it.
    struct AliasedTestIndex {
        temp: TempDir,
        real_root: PathBuf,
        alias_root: PathBuf,
        outside_root: PathBuf,
        sibling_root: PathBuf,
        config: UserConfig,
    }

    impl AliasedTestIndex {
        fn new(store_alias_as_root: bool) -> Self {
            let temp = TempDir::new().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            let real_root = base.join("real");
            let alias_root = base.join("alias");
            let outside_root = base.join("outside");
            let sibling_root = base.join("real-sibling");
            fs::create_dir_all(&real_root).unwrap();
            fs::create_dir_all(&outside_root).unwrap();
            fs::create_dir_all(&sibling_root).unwrap();
            symlink(&real_root, &alias_root).unwrap();

            let stored_root = if store_alias_as_root {
                alias_root.clone()
            } else {
                real_root.clone()
            };

            let mut config = UserConfig::default();
            config.daemon.database_path = Some(base.join("filefind.db"));
            config.daemon.paths = vec![stored_root.to_string_lossy().to_string()];

            let database = crate::test_support::fixture_database(&config);
            database
                .upsert_volume(&IndexedVolume {
                    id: None,
                    serial_number: "ALIASED-ROOT".into(),
                    label: None,
                    mount_point: stored_root.to_string_lossy().to_string(),
                    volume_type: VolumeType::Local,
                    is_online: true,
                    last_scan_time: None,
                    last_usn: None,
                })
                .unwrap();

            Self {
                temp,
                real_root,
                alias_root,
                outside_root,
                sibling_root,
                config,
            }
        }

        fn stored_root(&self) -> PathBuf {
            PathBuf::from(self.config.daemon.paths.first().unwrap())
        }

        fn open_database(&self) -> Database {
            crate::test_support::fixture_database(&self.config)
        }

        fn index_under_stored_root(&self, entries: &[&str]) {
            let database = self.open_database();
            let root = self.stored_root();
            let volume_id = database
                .get_volume_id_for_path(&root.to_string_lossy())
                .unwrap()
                .unwrap();
            for entry in entries {
                let is_directory = entry.ends_with('/');
                let relative = entry.trim_end_matches('/');
                let full_path = root.join(relative);
                let name = full_path.file_name().unwrap().to_string_lossy().to_string();
                database
                    .insert_file(&FileEntry {
                        id: None,
                        volume_id,
                        parent_id: None,
                        name,
                        full_path: full_path.to_string_lossy().to_string(),
                        is_directory,
                        size: 10,
                        created_time: None,
                        modified_time: None,
                        mft_reference: None,
                    })
                    .unwrap();
            }
        }

        fn indexed_relative(&self) -> Vec<String> {
            let root = self.stored_root().to_string_lossy().to_string();
            let mut paths: Vec<String> = self
                .open_database()
                .search_by_path("", 1000)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    entry
                        .full_path
                        .strip_prefix(&root)
                        .unwrap_or(&entry.full_path)
                        .trim_start_matches('/')
                        .to_string()
                })
                .collect();
            paths.sort();
            paths
        }

        fn updater(&self) -> IndexUpdater {
            crate::test_support::fixture_updater(&self.config)
        }
    }

    #[test]
    fn resolves_physical_changes_against_an_aliased_stored_root() {
        let index = AliasedTestIndex::new(true);
        fs::create_dir_all(index.real_root.join("Show Alpha")).unwrap();
        fs::create_dir_all(index.real_root.join("Movie/subs/forced")).unwrap();
        fs::write(index.real_root.join("Show Alpha/ep1.mkv"), "ep1").unwrap();
        fs::write(index.real_root.join("Movie/english.srt"), "en").unwrap();
        fs::write(index.real_root.join("Movie/forced.srt"), "fr").unwrap();
        // Simulate subs and its child already removed from disk before the batch runs.
        fs::remove_dir_all(index.real_root.join("Movie/subs")).unwrap();

        index.index_under_stored_root(&[
            "Show Alpha/",
            "ep1.mkv",
            "Movie/",
            "Movie/subs/",
            "Movie/subs/english.srt",
            "Movie/subs/forced/",
            "Movie/subs/forced/forced.srt",
        ]);

        let changes = [
            PathChange::moved_file(
                index.real_root.join("ep1.mkv"),
                index.real_root.join("Show Alpha/ep1.mkv"),
            ),
            PathChange::moved_file(
                index.real_root.join("Movie/subs/english.srt"),
                index.real_root.join("Movie/english.srt"),
            ),
            PathChange::moved_directory(
                index.real_root.join("Movie/subs/forced"),
                index.real_root.join("Movie/forced"),
            ),
            PathChange::removed_directory(index.real_root.join("Movie/subs")),
        ];

        let updater = index.updater();
        let report = updater.apply(&changes);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.moved, report.removed), (3, 1));
        assert_eq!(
            index.indexed_relative(),
            vec![
                "Movie",
                "Movie/english.srt",
                "Movie/forced",
                "Movie/forced/forced.srt",
                "Show Alpha",
                "Show Alpha/ep1.mkv",
            ]
        );

        let replay = updater.apply(&changes);
        assert_eq!((replay.moved, replay.removed, replay.not_indexed), (0, 0, 4));
    }

    #[test]
    fn resolves_aliased_changes_against_a_physical_stored_root() {
        let index = AliasedTestIndex::new(false);
        fs::write(index.real_root.join("renamed.txt"), "data").unwrap();
        index.index_under_stored_root(&["original.txt"]);

        let report = index.updater().apply(&[PathChange::moved_file(
            index.alias_root.join("original.txt"),
            index.alias_root.join("renamed.txt"),
        )]);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.moved, 1);
        assert_eq!(index.indexed_relative(), vec!["renamed.txt"]);
    }

    #[test]
    fn handles_pruned_parent_out_of_root_sibling_and_final_symlink() {
        let index = AliasedTestIndex::new(true);
        let outside_link = index.outside_root.join("link-to-root");
        symlink(&index.real_root, &outside_link).unwrap();
        fs::write(index.outside_root.join("moved-out.txt"), "out").unwrap();
        fs::write(index.sibling_root.join("sibling.txt"), "sib").unwrap();

        index.index_under_stored_root(&["pruned/nested/gone.txt", "leaving.txt", "kept.txt"]);

        let report = index.updater().apply(&[
            // Both file and its parent directories are already gone on disk.
            PathChange::removed_file(index.real_root.join("pruned/nested/gone.txt")),
            // Truly moved outside the indexed root.
            PathChange::moved_file(
                index.real_root.join("leaving.txt"),
                index.outside_root.join("moved-out.txt"),
            ),
            // Similarly prefixed sibling directory must not match the stored root.
            PathChange::removed_file(index.sibling_root.join("sibling.txt")),
            // A final symlink outside the root pointing to the root must not be followed.
            PathChange::removed_directory(outside_link),
        ]);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.moved, report.removed, report.not_indexed), (0, 2, 2));
        assert_eq!(index.indexed_relative(), vec!["kept.txt"]);
        let _keep_temp = &index.temp;
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_windows_aliased_index_roots {
    use std::fs;
    use std::process::{Command, Stdio};

    use cli_tools_common::test_support::{TempTree, create_junction};

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// Drive letters tried for the `subst` drive, picked from those rarely in use.
    const SUBST_LETTERS: [char; 6] = ['W', 'V', 'U', 'T', 'R', 'Q'];

    /// An index whose only configured root is `stored_root`, with the database in a directory outside it.
    struct RootIndex {
        stored_root: PathBuf,
        config: UserConfig,
    }

    /// A `subst` drive that is removed again when dropped.
    struct SubstDrive {
        letter: char,
    }

    impl RootIndex {
        /// Create an empty index in `database_directory` that stores `stored_root` as its root and volume.
        fn new(database_directory: &Path, stored_root: &Path) -> Self {
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(database_directory.join("filefind.redb"));
            config.daemon.paths = vec![stored_root.to_string_lossy().into_owned()];
            let index = Self {
                stored_root: stored_root.to_path_buf(),
                config,
            };
            index
                .open_database()
                .upsert_volume(&IndexedVolume {
                    id: None,
                    serial_number: "WINDOWS-ALIASED-ROOT".into(),
                    label: None,
                    mount_point: stored_root.to_string_lossy().into_owned(),
                    volume_type: VolumeType::Local,
                    is_online: true,
                    last_scan_time: None,
                    last_usn: None,
                })
                .unwrap();
            index
        }

        fn open_database(&self) -> Database {
            crate::test_support::fixture_database(&self.config)
        }

        /// Index the given paths relative to the stored root, marking those ending in a slash as directories.
        fn index(&self, entries: &[&str]) {
            let database = self.open_database();
            let volume_id = database
                .get_volume_id_for_path(&self.stored_root.to_string_lossy())
                .unwrap()
                .unwrap();
            for entry in entries {
                let full_path = entry
                    .split('/')
                    .filter(|component| !component.is_empty())
                    .fold(self.stored_root.clone(), |path, component| path.join(component));
                database
                    .insert_file(&FileEntry {
                        id: None,
                        volume_id,
                        parent_id: None,
                        name: full_path.file_name().unwrap().to_string_lossy().into_owned(),
                        full_path: full_path.to_string_lossy().into_owned(),
                        is_directory: entry.ends_with('/'),
                        size: 10,
                        created_time: None,
                        modified_time: None,
                        mft_reference: None,
                    })
                    .unwrap();
            }
        }

        /// The indexed paths relative to the stored root, with forward slashes, sorted.
        fn indexed(&self) -> Vec<String> {
            let root = self.stored_root.to_string_lossy().into_owned();
            let mut paths: Vec<String> = self
                .open_database()
                .search_by_path("", 1000)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    entry
                        .full_path
                        .strip_prefix(&root)
                        .unwrap_or(&entry.full_path)
                        .trim_start_matches('\\')
                        .replace('\\', "/")
                })
                .collect();
            paths.sort();
            paths
        }

        fn updater(&self) -> IndexUpdater {
            crate::test_support::fixture_updater(&self.config)
        }
    }

    impl SubstDrive {
        /// Map a free drive letter to `target`, or return `None` when no letter is free or `subst` fails.
        fn create(target: &Path) -> Option<Self> {
            let letter = SUBST_LETTERS
                .into_iter()
                .find(|letter| !Path::new(&format!(r"{letter}:\")).exists())?;
            let created = Command::new("subst")
                .arg(format!("{letter}:"))
                .arg(target)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            created.then_some(Self { letter })
        }

        /// The root directory of the drive, which is the `subst` target.
        fn root(&self) -> PathBuf {
            PathBuf::from(format!(r"{}:\", self.letter))
        }
    }

    impl Drop for SubstDrive {
        fn drop(&mut self) {
            let _ = Command::new("subst")
                .arg(format!("{}:", self.letter))
                .arg("/D")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// The plain canonical path of a directory in `tree`, created when missing.
    fn canonical_directory(tree: &TempTree, relative: &str) -> PathBuf {
        cli_tools_common::without_verbatim_prefix(&fs::canonicalize(tree.dir(relative)).unwrap())
    }

    #[test]
    fn physical_changes_resolve_against_a_root_stored_as_a_junction() {
        let tree = TempTree::new();
        let real_root = canonical_directory(&tree, "real");
        let junction = canonical_directory(&tree, "links").join("alias");
        create_junction(&real_root, &junction);
        tree.file_with("real/Show Alpha/ep1.mkv", "ep1");
        tree.file_with("real/Movie/forced/forced.srt", "fr");
        let index = RootIndex::new(&canonical_directory(&tree, "data"), &junction);
        index.index(&[
            "Show Alpha/",
            "ep1.mkv",
            "Movie/",
            "Movie/subs/",
            "Movie/subs/forced/",
            "Movie/subs/forced/forced.srt",
        ]);
        let changes = [
            PathChange::moved_file(real_root.join("ep1.mkv"), real_root.join(r"Show Alpha\ep1.mkv")),
            PathChange::moved_directory(real_root.join(r"Movie\subs\forced"), real_root.join(r"Movie\forced")),
            PathChange::removed_directory(real_root.join(r"Movie\subs")),
        ];

        let updater = index.updater();
        let report = updater.apply(&changes);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.moved, report.removed), (2, 1));
        assert_eq!(
            index.indexed(),
            [
                "Movie",
                "Movie/forced",
                "Movie/forced/forced.srt",
                "Show Alpha",
                "Show Alpha/ep1.mkv"
            ]
        );
        let replay = updater.apply(&changes);
        assert_eq!((replay.moved, replay.removed, replay.not_indexed), (0, 0, 3));
    }

    #[test]
    fn changes_through_a_junction_resolve_against_a_physical_root() {
        let tree = TempTree::new();
        let real_root = canonical_directory(&tree, "real");
        let junction = canonical_directory(&tree, "links").join("alias");
        create_junction(&real_root, &junction);
        tree.file_with("real/renamed.txt", "data");
        let index = RootIndex::new(&canonical_directory(&tree, "data"), &real_root);
        index.index(&["original.txt", "kept.txt"]);

        let report = index.updater().apply(&[PathChange::moved_file(
            junction.join("original.txt"),
            junction.join("renamed.txt"),
        )]);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.moved, 1);
        assert_eq!(index.indexed(), ["kept.txt", "renamed.txt"]);
    }

    #[test]
    fn a_junction_outside_the_root_and_a_similarly_named_sibling_do_not_match_the_root() {
        let tree = TempTree::new();
        let real_root = canonical_directory(&tree, "real");
        let sibling_root = canonical_directory(&tree, "real-sibling");
        let outside_junction = canonical_directory(&tree, "outside").join("link-to-root");
        create_junction(&real_root, &outside_junction);
        tree.file_with("real-sibling/sibling.txt", "sib");
        let index = RootIndex::new(&canonical_directory(&tree, "data"), &real_root);
        index.index(&["kept.txt"]);

        let report = index.updater().apply(&[
            PathChange::removed_file(sibling_root.join("sibling.txt")),
            PathChange::removed_directory(outside_junction),
        ]);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.removed, report.not_indexed), (0, 2));
        assert_eq!(index.indexed(), ["kept.txt"]);
    }

    #[test]
    fn changes_resolve_between_a_subst_drive_and_its_target_directory() {
        let tree = TempTree::new();
        let real_root = canonical_directory(&tree, "real");
        let Some(drive) = SubstDrive::create(&real_root) else {
            return;
        };
        tree.file_with("real/Show/ep1.mkv", "ep1");
        tree.file_with("real/renamed.txt", "data");

        // The drive is the stored root, and a tool reports the directory the drive maps to.
        let drive_index = RootIndex::new(&canonical_directory(&tree, "drive data"), &drive.root());
        drive_index.index(&["Show/", "ep1.mkv"]);
        let report = drive_index.updater().apply(&[PathChange::moved_file(
            real_root.join("ep1.mkv"),
            real_root.join(r"Show\ep1.mkv"),
        )]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.moved, 1);
        assert_eq!(drive_index.indexed(), ["Show", "Show/ep1.mkv"]);

        // The directory is the stored root, and a tool reports paths on the drive.
        let directory_index = RootIndex::new(&canonical_directory(&tree, "directory data"), &real_root);
        directory_index.index(&["original.txt"]);
        let report = directory_index.updater().apply(&[PathChange::moved_file(
            drive.root().join("original.txt"),
            drive.root().join("renamed.txt"),
        )]);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.moved, 1);
        assert_eq!(directory_index.indexed(), ["renamed.txt"]);
    }
}

#[cfg(test)]
mod test_created_entries {
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::index_queue::{drain_pending, enqueue, pending_count};
    use crate::types::{IndexedVolume, VolumeType};

    /// Create an index of the `indexed` directory in `tree`, whose `excluded` directory is left out.
    fn open_updater(tree: &TempTree, volume_type: VolumeType) -> IndexUpdater {
        let mut config = UserConfig::default();
        config.daemon.database_path = Some(tree.join("filefind.redb"));
        config.daemon.paths = vec![tree.dir("indexed").to_string_lossy().into_owned()];
        config.daemon.exclude = vec![tree.dir("indexed/excluded").to_string_lossy().into_owned()];
        let database = Database::open(&tree.join("filefind.redb")).unwrap();
        let root = tree.path().to_string_lossy().into_owned();
        database
            .upsert_volume(&IndexedVolume::new("CREATED".into(), root, volume_type))
            .unwrap();
        crate::test_support::fixture_updater(&config)
    }

    /// A creation at a fixed time.
    fn created(path: PathBuf, size: u64) -> PathChange {
        PathChange::created_file(path, size, Some(UNIX_EPOCH + Duration::from_secs(1000)))
    }

    #[test]
    fn a_queued_copy_reaches_the_index() {
        let tree = TempTree::new();
        let updater = open_updater(&tree, VolumeType::Local);
        // Nothing exists on disk, so this also shows that the change alone is enough.
        let directory = tree.join("indexed").join("show");
        let file = directory.join("one.mkv");
        let changes = [
            PathChange::created_directory(&directory, None),
            created(file.clone(), 5),
        ];
        assert_eq!(
            enqueue(updater.database(), &changes, false).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(pending_count(updater.database()).unwrap(), 2);

        let drain = drain_pending(&updater);
        assert_eq!(drain.report.errors, Vec::<String>::new());
        assert_eq!(drain.report.added, 2);
        let entry = |path: &Path| updater.database().get_file_by_path(&path.to_string_lossy()).unwrap();
        assert!(entry(&directory).unwrap().is_directory);
        let file = entry(&file).unwrap();
        assert_eq!(
            (file.name.as_str(), file.size, file.is_directory),
            ("one.mkv", 5, false)
        );
        assert_eq!(file.modified_time, Some(UNIX_EPOCH + Duration::from_secs(1000)));
    }

    #[test]
    fn an_overwritten_file_gets_its_new_size_once() {
        let tree = TempTree::new();
        let updater = open_updater(&tree, VolumeType::Local);
        let file = tree.join("indexed").join("one.mkv");
        assert_eq!(updater.apply(&[created(file.clone(), 5)]).added, 1);
        assert_eq!(updater.apply(&[created(file.clone(), 9)]).added, 1);
        let again = updater.apply(&[created(file.clone(), 9)]);
        assert_eq!((again.added, again.not_indexed), (0, 1));
        let entry = updater.database().get_file_by_path(&file.to_string_lossy()).unwrap();
        assert_eq!(entry.unwrap().size, 9);
        assert_eq!(updater.database().search_by_path("", 10).unwrap().len(), 1);
    }

    #[test]
    fn paths_that_do_not_belong_in_the_index_are_ignored() {
        let tree = TempTree::new();
        let updater = open_updater(&tree, VolumeType::Local);
        let report = updater.apply(&[
            created(tree.join("indexed").join("excluded").join("one.mkv"), 5),
            created(tree.join("outside").join("one.mkv"), 5),
        ]);
        assert_eq!((report.added, report.not_indexed), (0, 2));
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(updater.database().search_by_path("", 10).unwrap(), Vec::new());
    }

    #[test]
    fn a_file_on_an_ntfs_volume_carries_its_reference_and_a_missing_one_is_not_added() {
        let tree = TempTree::new();
        let updater = open_updater(&tree, VolumeType::Ntfs);
        let file = tree.join("indexed").join("one.mkv");
        assert_eq!(updater.apply(&[created(file.clone(), 5)]).added, 0);

        fs::write(&file, "video").unwrap();
        let reference = file_reference(&file);
        assert_eq!(
            updater.apply(&[created(file.clone(), 5)]).added,
            usize::from(reference.is_some())
        );
        let entry = updater.database().get_file_by_path(&file.to_string_lossy()).unwrap();
        assert_eq!(entry.and_then(|entry| entry.mft_reference), reference);
    }

    #[cfg(windows)]
    #[test]
    fn another_letter_case_updates_the_same_entry() {
        let tree = TempTree::new();
        let updater = open_updater(&tree, VolumeType::Local);
        let directory = tree.join("indexed").join("Show");
        let _ = updater.apply(&[
            PathChange::created_directory(&directory, None),
            created(directory.join("One.mkv"), 5),
        ]);
        let lowercase = tree.join("indexed").join("show");
        let report = updater.apply(&[
            PathChange::created_directory(&lowercase, None),
            created(lowercase.join("one.mkv"), 9),
            created(lowercase.join("two.mkv"), 9),
        ]);
        assert_eq!((report.added, report.not_indexed), (2, 1));
        let entries = updater.database().search_by_path("", 10).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|entry| entry.full_path.contains("Show")));
    }
}

#[cfg(test)]
mod test_shared_scope_and_volumes {
    #[cfg(unix)]
    use std::ffi::OsStr;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use tempfile::TempDir;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn cross_volume_directory_move_updates_volume_id_and_handles_missing_parent() {
        let temp = TempDir::new().unwrap();
        let root_a = temp.path().join("root_a");
        let root_b = temp.path().join("root_b");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        let mut config = UserConfig::default();
        config.daemon.database_path = Some(temp.path().join("filefind.db"));
        config.daemon.paths = vec![
            root_a.to_string_lossy().into_owned(),
            root_b.to_string_lossy().into_owned(),
        ];

        let database = crate::test_support::fixture_database(&config);
        let volume_a = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-A".into(),
                root_a.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();
        let volume_b = database
            .upsert_volume(&IndexedVolume::new(
                "VOL-B".into(),
                root_b.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();

        // Only the child is indexed.
        // The moved parent directory row itself is absent.
        let child_old = root_a.join("pack").join("episode.mkv");
        let child_new = root_b.join("pack").join("episode.mkv");
        database
            .insert_file(&FileEntry {
                id: None,
                volume_id: volume_a,
                parent_id: None,
                name: "episode.mkv".into(),
                full_path: child_old.to_string_lossy().into_owned(),
                is_directory: false,
                size: 12,
                created_time: None,
                modified_time: None,
                mft_reference: Some(99),
            })
            .unwrap();

        let updater = crate::test_support::fixture_updater(&config);
        let changes = [PathChange::moved_directory(root_a.join("pack"), root_b.join("pack"))];
        let report = updater.apply(&changes);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.moved, 1);

        let moved = database
            .get_file_by_path(&child_new.to_string_lossy())
            .unwrap()
            .unwrap();
        assert_eq!(moved.volume_id, volume_b);
        assert_eq!(moved.mft_reference, None);
        assert!(
            database
                .get_file_by_path(&child_old.to_string_lossy())
                .unwrap()
                .is_none()
        );

        // Replay after daemon or prior run already applied the move is a no-op.
        let replay = updater.apply(&changes);
        assert_eq!((replay.moved, replay.removed, replay.not_indexed), (0, 0, 1));
    }

    #[test]
    fn move_into_excluded_pattern_or_hidden_file_removes_entry_from_index() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("library");
        fs::create_dir_all(&root).unwrap();

        let mut config = UserConfig::default();
        config.daemon.database_path = Some(temp.path().join("filefind.db"));
        config.daemon.paths = vec![root.to_string_lossy().into_owned()];
        config.daemon.exclude = vec!["ignored_dir".into()];
        config.daemon.exclude_patterns = vec!["*.tmp".into()];

        let database = crate::test_support::fixture_database(&config);
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                "EXCL-VOL".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();

        for name in ["a.txt", "b.txt", "c.txt"] {
            let full_path = root.join(name);
            database
                .insert_file(&FileEntry::new(
                    volume_id,
                    name.into(),
                    full_path.to_string_lossy().into_owned(),
                    false,
                ))
                .unwrap();
        }

        let updater = crate::test_support::fixture_updater(&config);
        let report = updater.apply(&[
            PathChange::moved_file(root.join("a.txt"), root.join("a.tmp")),
            PathChange::moved_file(root.join("b.txt"), root.join(".hidden.txt")),
            PathChange::moved_file(root.join("c.txt"), root.join("ignored_dir").join("c.txt")),
        ]);

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.moved, report.removed), (0, 3));
        assert_eq!(database.search_by_path("", 100).unwrap(), []);
    }

    #[cfg(unix)]
    #[test]
    fn skips_and_reports_non_utf8_paths_without_lossy_keys() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();

        let mut config = UserConfig::default();
        config.daemon.database_path = Some(temp.path().join("filefind.db"));
        let database = crate::test_support::fixture_database(&config);
        database
            .upsert_volume(&IndexedVolume::new(
                "UTF8-VOL".into(),
                root.to_string_lossy().into_owned(),
                VolumeType::Local,
            ))
            .unwrap();

        let bad_path = root.join(OsStr::from_bytes(b"bad-\xff.txt"));
        let updater = crate::test_support::fixture_updater(&config);
        let report = updater.apply(&[PathChange::removed_file(bad_path)]);

        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("UTF-8"));
    }
}

#[cfg(test)]
#[cfg(windows)]
mod test_moved_file_references {
    use std::fs;

    use cli_tools_common::file_reference;
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// The photo folder tree moved in the tests, relative to the folder.
    const PHOTO_TREE: [&str; 5] = [
        "Day 1/",
        "Day 1/beach.jpg",
        "Day 1/dinner.heic",
        "Day 2/",
        "Day 2/hike.jpg",
    ];

    /// Two NTFS volumes of the index, standing in for two local drives, rooted in one temporary tree.
    struct TwoDrives {
        tree: TempTree,
        config: UserConfig,
        first_volume: i64,
        second_volume: i64,
    }

    impl TwoDrives {
        /// Create the `first` and `second` drive roots and index them as NTFS volumes.
        fn new() -> Self {
            let tree = TempTree::new();
            let first = tree.dir("first");
            let second = tree.dir("second");
            let mut config = UserConfig::default();
            config.daemon.database_path = Some(tree.join("filefind.db"));
            config.daemon.paths = vec![path_string(&first), path_string(&second)];
            let database = crate::test_support::fixture_database(&config);
            let first_volume = database
                .upsert_volume(&IndexedVolume::new(
                    "FIRST".into(),
                    path_string(&first),
                    VolumeType::Ntfs,
                ))
                .unwrap();
            let second_volume = database
                .upsert_volume(&IndexedVolume::new(
                    "SECOND".into(),
                    path_string(&second),
                    VolumeType::Ntfs,
                ))
                .unwrap();
            Self {
                tree,
                config,
                first_volume,
                second_volume,
            }
        }

        fn database(&self) -> Database {
            crate::test_support::fixture_database(&self.config)
        }

        /// Index an existing path on `volume_id` with its real file reference.
        fn index(&self, volume_id: i64, path: &Path) {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let mut entry = FileEntry::new(volume_id, name, path_string(path), path.is_dir());
            entry.mft_reference = file_reference(path);
            assert!(
                entry.mft_reference.is_some(),
                "{} has no file reference",
                path.display()
            );
            self.database().insert_file(&entry).unwrap();
        }

        /// Apply one change with the index updater and assert that it moved an indexed entry.
        fn apply(&self, change: PathChange) {
            let report = crate::test_support::fixture_updater(&self.config).apply(&[change]);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.moved, 1);
        }

        /// Assert that `path` is indexed on `volume_id` with the file reference it has on disk.
        fn assert_indexed_with_reference(&self, volume_id: i64, path: &Path) {
            let entry = self.database().get_file_by_path(&path_string(path)).unwrap().unwrap();
            assert_eq!(entry.volume_id, volume_id, "{}", path.display());
            assert!(
                entry.mft_reference.is_some(),
                "{} lost its file reference",
                path.display()
            );
            assert_eq!(entry.mft_reference, file_reference(path), "{}", path.display());
        }
    }

    /// The absolute spelling of `path` with native separators, as the updater stores and looks up paths.
    fn path_string(path: &Path) -> String {
        std::path::absolute(path).unwrap().to_string_lossy().into_owned()
    }

    /// Index a file of a share that was moved to the first drive, whose journal has already added the destination.
    fn move_from_share_that_the_journal_followed(drives: &TwoDrives) -> (PathBuf, PathBuf) {
        let share = drives.tree.dir("share");
        let source = drives.tree.file("share/movie.mkv");
        let volume = IndexedVolume::new_walked(&path_string(&share), VolumeType::Network);
        let share_volume = drives.database().upsert_volume(&volume).unwrap();
        let entry = FileEntry::new(share_volume, "movie.mkv".into(), path_string(&source), false);
        drives.database().insert_file(&entry).unwrap();
        let destination = drives.tree.join("first/movie.mkv");
        fs::rename(&source, &destination).unwrap();
        drives.index(drives.first_volume, &destination);
        (source, destination)
    }

    #[test]
    fn source_of_a_move_that_the_journal_added_leaves_the_index() {
        let drives = TwoDrives::new();
        let (source, destination) = move_from_share_that_the_journal_followed(&drives);

        drives.apply(PathChange::moved_file(source.clone(), destination.clone()));

        assert!(
            drives
                .database()
                .get_file_by_path(&path_string(&source))
                .unwrap()
                .is_none()
        );
        drives.assert_indexed_with_reference(drives.first_volume, &destination);
    }

    #[test]
    fn source_path_that_holds_another_file_stays_in_the_index() {
        let drives = TwoDrives::new();
        let (source, destination) = move_from_share_that_the_journal_followed(&drives);
        fs::write(&source, "another file").unwrap();

        let report = crate::test_support::fixture_updater(&drives.config)
            .apply(&[PathChange::moved_file(source.clone(), destination.clone())]);

        assert_eq!((report.moved, report.not_indexed), (0, 1), "{:?}", report.errors);
        assert!(
            drives
                .database()
                .get_file_by_path(&path_string(&source))
                .unwrap()
                .is_some()
        );
        drives.assert_indexed_with_reference(drives.first_volume, &destination);
    }

    #[test]
    fn video_renamed_within_a_drive_keeps_a_reference_that_a_later_delete_finds() {
        let drives = TwoDrives::new();
        let video = drives.tree.file("first/Movies/movie.2024.1080p.mkv");
        drives.index(drives.first_volume, &video);
        let renamed = drives.tree.join("first/Movies/Movie (2024).mkv");
        fs::rename(&video, &renamed).unwrap();

        drives.apply(PathChange::moved_file(&video, &renamed));

        drives.assert_indexed_with_reference(drives.first_volume, &renamed);
        let reference = file_reference(&renamed).unwrap();
        let deleted = drives
            .database()
            .delete_files_by_mft_references(drives.first_volume, &[reference])
            .unwrap();
        assert_eq!(deleted, 1);
    }

    #[test]
    fn video_moved_to_another_drive_takes_the_reference_of_the_copy() {
        let drives = TwoDrives::new();
        let video = drives.tree.file("first/Movies/movie.mkv");
        drives.index(drives.first_volume, &video);
        let moved = drives.tree.dir("second/Movies").join("movie.mkv");
        fs::copy(&video, &moved).unwrap();
        fs::remove_file(&video).unwrap();

        drives.apply(PathChange::moved_file(&video, &moved));

        drives.assert_indexed_with_reference(drives.second_volume, &moved);
    }

    #[test]
    fn nested_photo_folder_moved_to_another_drive_takes_the_references_of_the_copies() {
        let drives = TwoDrives::new();
        let folder = drives.tree.dir("first/Photos/Trip");
        drives.index(drives.first_volume, &folder);
        for relative in PHOTO_TREE {
            let path = if let Some(directory) = relative.strip_suffix('/') {
                drives.tree.dir(&format!("first/Photos/Trip/{directory}"))
            } else {
                drives.tree.file(&format!("first/Photos/Trip/{relative}"))
            };
            drives.index(drives.first_volume, &path);
        }
        let moved = drives.tree.dir("second/Photos").join("Trip");
        cli_tools_common::copy_dir_recursive(&folder, &moved).unwrap();
        fs::remove_dir_all(&folder).unwrap();

        drives.apply(PathChange::moved_directory(&folder, &moved));

        drives.assert_indexed_with_reference(drives.second_volume, &moved);
        for relative in PHOTO_TREE {
            drives.assert_indexed_with_reference(drives.second_volume, &moved.join(relative.trim_end_matches('/')));
        }
    }

    #[test]
    fn photo_folder_renamed_within_a_drive_keeps_its_references() {
        let drives = TwoDrives::new();
        let folder = drives.tree.dir("first/Photos/Trip");
        drives.index(drives.first_volume, &folder);
        let photo = drives.tree.file("first/Photos/Trip/beach.jpg");
        drives.index(drives.first_volume, &photo);
        let renamed = drives.tree.join("first/Photos/Trip 2024");
        fs::rename(&folder, &renamed).unwrap();

        drives.apply(PathChange::moved_directory(&folder, &renamed));

        drives.assert_indexed_with_reference(drives.first_volume, &renamed);
        drives.assert_indexed_with_reference(drives.first_volume, &renamed.join("beach.jpg"));
    }
}

#[cfg(test)]
mod test_moved_directory_exclusions {
    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    #[test]
    fn directory_move_prunes_newly_excluded_nested_directory_and_leaf_while_keeping_allowed_sibling_and_neighbor() {
        let tree = TempTree::new();
        let root = tree.path().canonicalize().unwrap();
        let root_str = root.to_string_lossy().into_owned();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                format!("path:{root_str}"),
                root_str.clone(),
                VolumeType::Local,
            ))
            .unwrap();

        let seed = [
            ("Draft", true),
            ("Draft/keep.txt", false),
            ("Draft/private.txt", false),
            ("Draft/secret", true),
            ("Draft/secret/deep", true),
            ("Draft/secret/deep/hidden.txt", false),
            ("DraftBackup", true),
            ("DraftBackup/stay.txt", false),
        ];
        for (relative, is_dir) in seed {
            let full = root.join(relative).to_string_lossy().into_owned();
            let name = Path::new(relative).file_name().unwrap().to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry::new(volume_id, name, full, is_dir))
                .unwrap();
        }

        let scope = IndexScope::new(
            vec![root_str],
            Vec::new(),
            vec!["*/Published/private.txt".to_string(), "*/Published/secret".to_string()],
        );
        let updater = IndexUpdater::from_shared_database(Arc::new(database), scope);

        let report = updater.apply(&[PathChange::moved_directory(root.join("Draft"), root.join("Published"))]);
        assert_eq!(report.errors, Vec::<String>::new());

        let mut remaining: Vec<String> = updater
            .database
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| {
                Path::new(&entry.full_path)
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        remaining.sort();

        assert_eq!(
            remaining,
            vec!["DraftBackup", "DraftBackup/stay.txt", "Published", "Published/keep.txt",]
        );
    }

    #[test]
    fn directory_move_without_parent_row_still_prunes_newly_excluded_children() {
        let tree = TempTree::new();
        let root = tree.path().canonicalize().unwrap();
        let root_str = root.to_string_lossy().into_owned();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                format!("path:{root_str}"),
                root_str.clone(),
                VolumeType::Local,
            ))
            .unwrap();

        for relative in ["Draft/keep.txt", "Draft/private.txt"] {
            let full = root.join(relative).to_string_lossy().into_owned();
            let name = Path::new(relative).file_name().unwrap().to_string_lossy().into_owned();
            database
                .insert_file(&FileEntry::new(volume_id, name, full, false))
                .unwrap();
        }

        let scope = IndexScope::new(vec![root_str], Vec::new(), vec!["*/Published/private.txt".to_string()]);
        let updater = IndexUpdater::from_shared_database(Arc::new(database), scope);

        let report = updater.apply(&[PathChange::moved_directory(root.join("Draft"), root.join("Published"))]);
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(report.moved, 1);

        let remaining: Vec<String> = updater
            .database
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect();
        assert_eq!(
            remaining,
            vec![root.join("Published/keep.txt").to_string_lossy().into_owned()]
        );
    }
}

#[cfg(test)]
mod test_index_updates_mutation_gaps {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::types::{FileEntry, IndexedVolume, VolumeType};
    use cli_tools_common::test_support::TempTree;

    #[test]
    fn apply_simultaneous_file_moves_swaps_indexed_files_and_reports_counts() {
        let tree = TempTree::new();
        let root = tree.path().canonicalize().unwrap();
        let root_str = root.to_string_lossy().into_owned();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                format!("path:{root_str}"),
                root_str.clone(),
                VolumeType::Local,
            ))
            .unwrap();

        let first = root.join("a.txt");
        let second = root.join("b.txt");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "a.txt".to_string(),
                first.to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "b.txt".to_string(),
                second.to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();

        let updater = IndexUpdater {
            database: Arc::new(database),
            scope: IndexScope::new(vec![root_str], Vec::new(), Vec::new()),
        };
        let report = updater.apply_simultaneous_file_moves(&[
            PathChange::moved_file(&first, &second),
            PathChange::moved_file(&second, &first),
        ]);
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(report.moved, 2);
    }

    #[test]
    fn collect_stored_roots_skips_empty_entries_and_deduplicates() {
        let database = Database::open_in_memory().unwrap();
        database
            .upsert_volume(&IndexedVolume::new(
                "empty".to_string(),
                String::new(),
                VolumeType::Local,
            ))
            .unwrap();
        database
            .upsert_volume(&IndexedVolume::new(
                "vol1".to_string(),
                "/media/one".to_string(),
                VolumeType::Local,
            ))
            .unwrap();

        let updater = IndexUpdater {
            database: Arc::new(database),
            scope: IndexScope::new(
                vec![String::new(), "/media/two".to_string(), "/media/one".to_string()],
                Vec::new(),
                Vec::new(),
            ),
        };
        let session = updater.database.begin_write_session().unwrap();
        let roots = updater.collect_stored_roots(&session);
        assert_eq!(roots, vec!["/media/two".to_string(), "/media/one".to_string()]);
    }

    #[test]
    fn apply_move_treats_indexed_directory_row_as_directory_and_reports_pruned_only_moves_as_removed() {
        let tree = TempTree::new();
        let root = tree.path().canonicalize().unwrap();
        let root_str = root.to_string_lossy().into_owned();
        let database = Database::open_in_memory().unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new(
                format!("path:{root_str}"),
                root_str.clone(),
                VolumeType::Local,
            ))
            .unwrap();

        // Directory row + child moved using a file move hint (`is_directory = false`):
        // the stored `is_directory = true` flag must still move its subtree.
        let dir_old = root.join("DirA");
        let dir_new = root.join("DirB");
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "DirA".to_string(),
                dir_old.to_string_lossy().into_owned(),
                true,
            ))
            .unwrap();
        database
            .insert_file(&FileEntry::new(
                volume_id,
                "child.txt".to_string(),
                dir_old.join("child.txt").to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();

        let updater = IndexUpdater {
            database: Arc::new(database),
            scope: IndexScope::new(vec![root_str], Vec::new(), vec!["*/Pruned/*".to_string()]),
        };

        let moved_report = updater.apply(&[PathChange::moved_file(&dir_old, &dir_new)]);
        assert_eq!(moved_report.moved, 1);
        assert!(
            updater
                .database
                .get_file_by_path(&dir_new.join("child.txt").to_string_lossy())
                .unwrap()
                .is_some()
        );

        // Move a subtree without a parent row so all descendants get pruned under `*/Pruned/*`:
        // `outcome.moved == 0` and `outcome.pruned > 0` must report `removed == 1`.
        let orphan_dir = root.join("Orphan");
        updater
            .database
            .insert_file(&FileEntry::new(
                volume_id,
                "secret.txt".to_string(),
                orphan_dir.join("secret.txt").to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();
        let pruned_report = updater.apply(&[PathChange::moved_directory(&orphan_dir, root.join("Pruned"))]);
        assert_eq!(pruned_report.moved, 0);
        assert_eq!(pruned_report.removed, 1);

        // Remove a subtree without a parent row via `apply_removal`.
        let removable_dir = root.join("Removable");
        updater
            .database
            .insert_file(&FileEntry::new(
                volume_id,
                "inside.txt".to_string(),
                removable_dir.join("inside.txt").to_string_lossy().into_owned(),
                false,
            ))
            .unwrap();
        let remove_report = updater.apply(&[PathChange::removed_directory(&removable_dir)]);
        assert_eq!(remove_report.removed, 1);
        assert_eq!(remove_report.not_indexed, 0);
    }

    #[test]
    fn textual_relative_depth_and_destination_resolution_prefer_exact_matches() {
        assert_eq!(root_resolver::textual_relative_depth("/media", "/media"), 0);
        assert_eq!(root_resolver::textual_relative_depth("/media/a/b", "/media"), 2);
        assert_eq!(root_resolver::textual_relative_depth("/media//a", "/media"), 1);

        #[cfg(unix)]
        {
            let tree = TempTree::new();
            let real_dir = tree.path().join("real");
            let alias_one = tree.path().join("alias_one");
            let alias_two = tree.path().join("alias_two");
            std::fs::create_dir(&real_dir).unwrap();
            symlink(&real_dir, &alias_one).unwrap();
            symlink(&real_dir, &alias_two).unwrap();

            let real_str = real_dir.to_string_lossy().into_owned();
            let alias_one_str = alias_one.to_string_lossy().into_owned();
            let alias_two_str = alias_two.to_string_lossy().into_owned();

            // Exact textual match wins over symlink alias at the same relative depth.
            let dest = alias_one.join("clip.mp4").to_string_lossy().into_owned();
            let resolved = RootResolver::new(vec![real_str, alias_one_str.clone()]).resolve_destination(&dest);
            assert_eq!(resolved, dest);

            // Ambiguous aliased entries and subtrees at the same depth return None.
            let database = Database::open_in_memory().unwrap();
            let vol_one = database
                .upsert_volume(&IndexedVolume::new(
                    "v1".to_string(),
                    alias_one_str.clone(),
                    VolumeType::Local,
                ))
                .unwrap();
            let vol_two = database
                .upsert_volume(&IndexedVolume::new(
                    "v2".to_string(),
                    alias_two_str.clone(),
                    VolumeType::Local,
                ))
                .unwrap();
            for (vol_id, base) in [(vol_one, &alias_one), (vol_two, &alias_two)] {
                database
                    .insert_file(&FileEntry::new(
                        vol_id,
                        "dup.txt".to_string(),
                        base.join("sub/dup.txt").to_string_lossy().into_owned(),
                        false,
                    ))
                    .unwrap();
            }
            let updater = IndexUpdater {
                database: Arc::new(database),
                scope: IndexScope::new(
                    vec![alias_one_str.clone(), alias_two_str.clone()],
                    Vec::new(),
                    Vec::new(),
                ),
            };
            let roots = RootResolver::new(vec![alias_one_str, alias_two_str]);
            let session = updater.database.begin_write_session().unwrap();
            assert!(
                IndexUpdater::find_indexed_entry(&session, &real_dir.join("sub/dup.txt").to_string_lossy(), &roots)
                    .unwrap()
                    .is_none()
            );
            assert!(
                IndexUpdater::find_indexed_subtree(&session, &real_dir.join("sub").to_string_lossy(), &roots)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[cfg(test)]
mod test_update_default_index {
    use std::fs;
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;
    use crate::config::{CONFIG_PATH_ENV, DATABASE_PATH_ENV};
    use crate::types::{FileEntry, IndexedVolume, VolumeType};

    /// Environment variable that names the directory of the files for the child test.
    const CHILD_ROOT_ENV: &str = "FILEFIND_UPDATE_DEFAULT_INDEX_TEST_ROOT";

    /// Full name of the child test, which updates the index that the environment names.
    const CHILD_TEST_NAME: &str = "index_updates::test_update_default_index::child_updates_the_environment_index";

    /// Run the child test on an index of "a.txt", "b.txt", and "c.txt" and return its output with the indexed names.
    ///
    /// The environment of this process cannot change without unsafe code,
    /// and the config path is read once per process.
    fn run_child(config_of_root: impl Fn(&str) -> String) -> (String, Vec<String>) {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root_text = root.to_str().unwrap().to_string();
        let config_path = temp.path().join("filefind.toml");
        fs::write(&config_path, config_of_root(&root_text)).unwrap();
        let database_path = temp.path().join("filefind.redb");
        let database = Database::open(&database_path).unwrap();
        let volume_id = database
            .upsert_volume(&IndexedVolume::new("TEST".into(), root_text, VolumeType::Local))
            .unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            let full_path = root.join(name).to_str().unwrap().to_string();
            database
                .insert_file(&FileEntry::new(volume_id, name.into(), full_path, false))
                .unwrap();
        }
        drop(database);

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                CHILD_TEST_NAME,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ROOT_ENV, &root)
            .env(DATABASE_PATH_ENV, &database_path)
            .env(CONFIG_PATH_ENV, &config_path)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "the child test did not run: {stdout}");
        let mut names: Vec<String> = Database::open(&database_path)
            .unwrap()
            .search_by_path("", 100)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        (stdout, names)
    }

    #[test]
    fn both_updates_change_the_index_of_the_config() {
        let (stdout, names) = run_child(|root| format!("[daemon]\npaths = ['{root}']\n"));

        assert!(
            stdout.contains("moved: []") && stdout.contains("swapped: []"),
            "{stdout}"
        );
        assert_eq!(names, ["b2.txt", "c2.txt", "moved.txt"]);
    }

    #[test]
    fn a_broken_config_is_a_warning_of_both_updates() {
        let (stdout, names) = run_child(|_| "[daemon\npaths = 1".into());

        assert_eq!(stdout.matches("filefind.toml").count(), 2, "{stdout}");
        assert_eq!(names, ["a.txt", "b.txt", "c.txt"]);
    }

    #[test]
    #[ignore = "runs only as the child process of the other tests in this module"]
    fn child_updates_the_environment_index() {
        let Some(root) = std::env::var_os(CHILD_ROOT_ENV).map(PathBuf::from) else {
            return;
        };
        let moved = |from: &str, to: &str| PathChange::moved_file(root.join(from), root.join(to));
        println!("moved: {:?}", update_default_index(&[moved("a.txt", "moved.txt")]));
        println!(
            "swapped: {:?}",
            update_default_index_simultaneous_file_moves(&[moved("b.txt", "b2.txt"), moved("c.txt", "c2.txt")])
        );
    }
}

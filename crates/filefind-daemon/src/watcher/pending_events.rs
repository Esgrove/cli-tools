//! Debouncing of `notify` file system events into index changes, including rename pairing.
//!
//! Renames arrive differently per platform.
//! Linux reports one event with both paths, Windows reports the old name and the new name as two events,
//! and macOS reports each affected path without saying which side it is.
//! This module turns all of them into [`FileChangeEvent::Renamed`] when both sides are known,
//! and into a delete or a create of the existing side otherwise,
//! so watched network and non-NTFS drives follow renames like the USN journal does for NTFS drives.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind};

use filefind_common::scope::{is_windows_style_path, path_to_utf8};
use filefind_common::types::FileChangeEvent;
use filefind_common::{IndexScope, extract_drive_letter_from_str};
use tracing::warn;

use super::is_root_available;

/// Changes waiting for their debounce period, keyed by the path they apply to.
#[derive(Debug, Default)]
pub(super) struct PendingEvents {
    /// The latest change for each path, with the time it was first seen.
    changes: HashMap<PathBuf, PendingChange>,
    /// Deletions of original paths detached from pending renames whose destination was removed or overwritten.
    detached_deletes: Vec<PendingChange>,
    /// Old names of renames whose new name has not arrived yet, oldest first.
    rename_sources: VecDeque<PendingRenameSource>,
    /// Sequence number given to the next recorded change.
    next_sequence: u64,
    /// A path was missing while its watched root or its volume was gone, so only a scan can tell what happened to it.
    has_unavailable_root: bool,
}

/// A pending debounced file change paired with when it was first seen.
#[derive(Debug)]
struct PendingChange {
    /// Latest coalesced change event for the path.
    event: FileChangeEvent,
    /// Timestamp when this path first entered the debounce window.
    first_seen: Instant,
    /// Arrival order of the change that `event` holds, used to emit changes in the order they happened.
    sequence: u64,
}

/// Old name of an unpaired rename waiting for its destination event.
#[derive(Debug)]
struct PendingRenameSource {
    /// Original path before the rename.
    path: PathBuf,
    /// Watched root or volume key used to keep rename pairing within one root or volume.
    scope_key: Option<String>,
    /// Whether the old path was excluded.
    /// Kept as a placeholder so its paired destination does not steal an earlier source.
    excluded: bool,
    /// Timestamp when the old-name event was observed.
    seen_at: Instant,
    /// Arrival order of the old-name event.
    sequence: u64,
}

impl PendingEvents {
    /// Create an empty set of pending events.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Merge one `notify` event into the pending changes, skipping excluded or non-UTF-8 paths.
    pub(super) fn ingest_with_scope(&mut self, event: Event, scope: &IndexScope, now: Instant) {
        let is_excluded = |path: &PathBuf| {
            let Ok(path_str) = path_to_utf8(path) else {
                warn!("Skipping non-UTF-8 watcher path: {}", path.display());
                return true;
            };
            scope.is_excluded(path_str, scope.most_specific_root(path_str))
        };

        match event.kind {
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                let mut paths = event.paths.into_iter();
                if let (Some(from), Some(to)) = (paths.next(), paths.next()) {
                    match (is_excluded(&from), is_excluded(&to)) {
                        (false, false) => self.rename(from, to, now),
                        (false, true) => self.insert(from.clone(), FileChangeEvent::Deleted(from), now),
                        (true, false) => self.insert(to.clone(), FileChangeEvent::Created(to), now),
                        (true, true) => {}
                    }
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                for path in event.paths {
                    let excluded = is_excluded(&path);
                    let scope_key = rename_scope_key(&path, scope);
                    let sequence = self.next_sequence();
                    self.rename_sources.push_back(PendingRenameSource {
                        path,
                        scope_key,
                        excluded,
                        seen_at: now,
                        sequence,
                    });
                }
            }
            EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                for path in event.paths {
                    let scope_key = rename_scope_key(&path, scope);
                    let source = self
                        .rename_sources
                        .iter()
                        .rposition(|pending| pending.scope_key == scope_key)
                        .and_then(|index| self.rename_sources.remove(index));
                    match (source, is_excluded(&path)) {
                        (Some(source), false) if !source.excluded => self.rename(source.path, path, now),
                        (Some(source), true) if !source.excluded => {
                            self.insert(source.path.clone(), FileChangeEvent::Deleted(source.path), now);
                        }
                        (_, false) => self.insert(path.clone(), FileChangeEvent::Created(path), now),
                        (_, true) => {}
                    }
                }
            }
            EventKind::Modify(ModifyKind::Name(_)) => {
                // The platform does not say which side of the rename a path is,
                // so the path that still exists is the new name and a missing one is the old name.
                for path in event.paths {
                    if is_excluded(&path) {
                        continue;
                    }
                    let change = if path.exists() {
                        FileChangeEvent::Created(path.clone())
                    } else if is_available(&path, scope) {
                        FileChangeEvent::Deleted(path.clone())
                    } else {
                        self.has_unavailable_root = true;
                        continue;
                    };
                    self.insert(path, change, now);
                }
            }
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                for path in event.paths {
                    if is_excluded(&path) {
                        continue;
                    }
                    let change = match event.kind {
                        EventKind::Create(_) => FileChangeEvent::Created(path.clone()),
                        EventKind::Remove(_) => FileChangeEvent::Deleted(path.clone()),
                        _ => FileChangeEvent::Modified(path.clone()),
                    };
                    let is_late_modification = matches!(change, FileChangeEvent::Modified(_))
                        && matches!(
                            self.changes.get(&path),
                            Some(PendingChange {
                                event: FileChangeEvent::Deleted(_),
                                ..
                            })
                        );
                    // A late modification of a deleted path changes nothing, unless the path exists again.
                    if is_late_modification && std::fs::symlink_metadata(&path).is_err() {
                        if !is_available(&path, scope) {
                            self.has_unavailable_root = true;
                            self.changes.remove(&path);
                        }
                        continue;
                    }
                    self.insert(path, change, now);
                }
            }
            _ => {}
        }
    }

    /// Return whether a path went missing with its watched root or its volume since the last call.
    pub(super) const fn take_unavailable_root(&mut self) -> bool {
        std::mem::replace(&mut self.has_unavailable_root, false)
    }

    /// Test helper that ingests an event using only directory exclusion rules.
    #[cfg(test)]
    pub(super) fn ingest(&mut self, event: Event, exclude_patterns: &[String], now: Instant) {
        let scope = IndexScope::new(Vec::new(), exclude_patterns.to_vec(), Vec::new());
        self.ingest_with_scope(event, &scope, now);
    }

    /// Remove and return the changes that have waited at least `debounce`.
    ///
    /// A rename whose new name never arrived within the debounce period becomes a delete of the old name.
    /// Changes come out in the order they arrived.
    pub(super) fn take_due(&mut self, now: Instant, debounce: Duration) -> Vec<FileChangeEvent> {
        let mut due: Vec<(u64, FileChangeEvent)> = Vec::new();
        while let Some(pending) = self.rename_sources.front() {
            if now.duration_since(pending.seen_at) < debounce {
                break;
            }
            if let Some(pending) = self.rename_sources.pop_front()
                && !pending.excluded
            {
                due.push((pending.sequence, FileChangeEvent::Deleted(pending.path)));
            }
        }
        self.detached_deletes.retain(|pending| {
            if now.duration_since(pending.first_seen) >= debounce {
                due.push((pending.sequence, pending.event.clone()));
                false
            } else {
                true
            }
        });
        self.changes.retain(|_path, pending| {
            if now.duration_since(pending.first_seen) >= debounce {
                due.push((pending.sequence, pending.event.clone()));
                false
            } else {
                true
            }
        });
        in_arrival_order(due)
    }

    /// Remove and return every pending change, for example when the watcher stops.
    pub(super) fn take_all(&mut self) -> Vec<FileChangeEvent> {
        let mut all: Vec<(u64, FileChangeEvent)> = self
            .rename_sources
            .drain(..)
            .filter(|pending| !pending.excluded)
            .map(|pending| (pending.sequence, FileChangeEvent::Deleted(pending.path)))
            .collect();
        all.extend(
            self.detached_deletes
                .drain(..)
                .map(|pending| (pending.sequence, pending.event)),
        );
        all.extend(
            self.changes
                .drain()
                .map(|(_, pending)| (pending.sequence, pending.event)),
        );
        in_arrival_order(all)
    }

    /// Record a rename, folding it into any pending change of the old path.
    ///
    /// A chain of renames stays as it happened when another pending change touches either end of it,
    /// as in a swap of two names through a temporary one, since no single rename in its place has a correct order.
    fn rename(&mut self, from: PathBuf, to: PathBuf, now: Instant) {
        let pending = if self.is_chain_entangled(&from, &to) {
            None
        } else {
            self.changes.remove(&from)
        };
        let (event, first_seen, sequence) = match pending {
            // A file created and renamed within the debounce period is simply created at its new name.
            Some(PendingChange {
                event: FileChangeEvent::Created(_),
                first_seen,
                ..
            }) => (FileChangeEvent::Created(to.clone()), first_seen, self.next_sequence()),
            // A chain of renames keeps the original old name and earliest sequence
            // so any later reuse of the original path stays ordered after the rename.
            Some(PendingChange {
                event: FileChangeEvent::Renamed { from: original, .. },
                first_seen,
                sequence,
            }) => (
                FileChangeEvent::Renamed {
                    from: original,
                    to: to.clone(),
                },
                first_seen,
                sequence,
            ),
            _ => (
                FileChangeEvent::Renamed { from, to: to.clone() },
                now,
                self.next_sequence(),
            ),
        };
        if let Some(PendingChange {
            event: FileChangeEvent::Renamed {
                from: overwritten_origin,
                ..
            },
            first_seen: overwritten_seen,
            sequence: overwritten_sequence,
        }) = self.changes.insert(
            to,
            PendingChange {
                event,
                first_seen,
                sequence,
            },
        ) {
            self.detached_deletes.push(PendingChange {
                event: FileChangeEvent::Deleted(overwritten_origin),
                first_seen: overwritten_seen,
                sequence: overwritten_sequence,
            });
        }
    }

    /// Whether another pending change touches the first name or `to`, the last name,
    /// of the chain that a pending rename to `from` starts.
    fn is_chain_entangled(&self, from: &Path, to: &Path) -> bool {
        let Some(PendingChange {
            event: FileChangeEvent::Renamed { from: original, .. },
            ..
        }) = self.changes.get(from)
        else {
            return false;
        };
        let is_end = |path: &Path| path == original || path == to;
        let other_changes = self
            .changes
            .iter()
            .filter(|(path, _)| path.as_path() != from)
            .map(|(_, pending)| pending);
        self.rename_sources.iter().any(|source| is_end(&source.path))
            || other_changes
                .chain(&self.detached_deletes)
                .any(|pending| match &pending.event {
                    FileChangeEvent::Renamed { from, to } => is_end(from) || is_end(to),
                    FileChangeEvent::Created(path)
                    | FileChangeEvent::Modified(path)
                    | FileChangeEvent::Deleted(path) => is_end(path),
                })
    }

    /// Record a change for `path`, keeping a pending create or rename when a modify arrives afterwards.
    fn insert(&mut self, path: PathBuf, change: FileChangeEvent, now: Instant) {
        let sequence = self.next_sequence();
        let mut detached_origin = None;
        self.changes
            .entry(path)
            .and_modify(|pending| {
                let keeps_existing = matches!(
                    (&pending.event, &change),
                    (
                        FileChangeEvent::Created(_) | FileChangeEvent::Renamed { .. },
                        FileChangeEvent::Modified(_)
                    )
                );
                if !keeps_existing {
                    if let FileChangeEvent::Renamed { from: original, .. } = &pending.event {
                        detached_origin = Some(PendingChange {
                            event: FileChangeEvent::Deleted(original.clone()),
                            first_seen: pending.first_seen,
                            sequence: pending.sequence,
                        });
                    }
                    pending.event = change.clone();
                    pending.sequence = sequence;
                }
            })
            .or_insert(PendingChange {
                event: change,
                first_seen: now,
                sequence,
            });
        if let Some(detached) = detached_origin {
            self.detached_deletes.push(detached);
        }
    }

    /// Take the sequence number for a newly recorded change.
    const fn next_sequence(&mut self) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        sequence
    }
}

/// Sort changes by arrival, so a rename is applied before a new file that takes the old name, for example.
fn in_arrival_order(mut changes: Vec<(u64, FileChangeEvent)>) -> Vec<FileChangeEvent> {
    changes.sort_unstable_by_key(|(sequence, _)| *sequence);
    changes.into_iter().map(|(_, change)| change).collect()
}

/// Return whether the watched root and the volume of `path` are there.
fn is_available(path: &Path, scope: &IndexScope) -> bool {
    let root = path.to_str().and_then(|path| scope.most_specific_root(path));
    is_root_available(path, root.map(Path::new))
}

/// Compute the watched-root or volume key used to keep rename pairing within one root or volume.
fn rename_scope_key(path: &Path, scope: &IndexScope) -> Option<String> {
    let path_str = path.to_string_lossy();
    if let Some(root) = scope.most_specific_root(&path_str) {
        if is_windows_style_path(root) {
            return Some(format!(
                "root:{}",
                root.replace('/', "\\").trim_end_matches('\\').to_lowercase()
            ));
        }
        let trimmed = root.trim_end_matches('/');
        let normalized = if trimmed.is_empty() { "/" } else { trimmed };
        return Some(format!("root:{normalized}"));
    }
    if let Some(drive) = extract_drive_letter_from_str(&path_str) {
        return Some(format!("drive:{drive}"));
    }
    if let Some(share) = unc_share_prefix(&path_str) {
        return Some(format!("unc:{share}"));
    }
    None
}

/// Extract the lowercase `\\server\share` prefix from a UNC path, if `path` is a UNC path.
fn unc_share_prefix(path: &str) -> Option<String> {
    let remainder = path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//"))?;
    let mut parts = remainder.split(['\\', '/']).filter(|part| !part.is_empty());
    let server = parts.next()?;
    let share = parts.next()?;
    Some(format!(r"\\{}\{}", server.to_lowercase(), share.to_lowercase()))
}

#[cfg(test)]
mod test_pending_events {
    use std::path::Path;

    use notify::event::{CreateKind, DataChange, RemoveKind};

    use super::*;

    const DEBOUNCE: Duration = Duration::from_millis(100);

    fn event(kind: EventKind, paths: &[&str]) -> Event {
        paths
            .iter()
            .fold(Event::new(kind), |event, path| event.add_path(PathBuf::from(path)))
    }

    fn rename(mode: RenameMode, paths: &[&str]) -> Event {
        event(EventKind::Modify(ModifyKind::Name(mode)), paths)
    }

    fn renamed(from: &str, to: &str) -> FileChangeEvent {
        FileChangeEvent::Renamed {
            from: PathBuf::from(from),
            to: PathBuf::from(to),
        }
    }

    fn describe(changes: &[FileChangeEvent]) -> Vec<String> {
        let mut described: Vec<String> = changes.iter().map(ToString::to_string).collect();
        described.sort();
        described
    }

    /// Describe changes in the order they are emitted.
    fn in_order(changes: &[FileChangeEvent]) -> Vec<String> {
        changes.iter().map(ToString::to_string).collect()
    }

    fn take_after_debounce(pending: &mut PendingEvents, start: Instant) -> Vec<String> {
        describe(&pending.take_due(start + DEBOUNCE, DEBOUNCE))
    }

    #[test]
    fn rename_with_both_paths_becomes_a_rename() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::Both, &["old.txt", "new.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[renamed("old.txt", "new.txt")])
        );
    }

    #[test]
    fn separate_old_and_new_names_pair_into_a_rename() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::From, &["old.txt"]), &[], start);
        pending.ingest(rename(RenameMode::To, &["new.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[renamed("old.txt", "new.txt")])
        );
    }

    #[test]
    fn consecutive_renames_pair_in_order() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::From, &["first.txt"]), &[], start);
        pending.ingest(rename(RenameMode::To, &["first renamed.txt"]), &[], start);
        pending.ingest(rename(RenameMode::From, &["second.txt"]), &[], start);
        pending.ingest(rename(RenameMode::To, &["second renamed.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[
                renamed("first.txt", "first renamed.txt"),
                renamed("second.txt", "second renamed.txt"),
            ])
        );
    }

    #[test]
    fn old_name_without_a_new_name_becomes_a_delete() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::From, &["moved away.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Deleted(PathBuf::from("moved away.txt"))])
        );
    }

    #[test]
    fn new_name_without_an_old_name_becomes_a_create() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::To, &["moved in.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Created(PathBuf::from("moved in.txt"))])
        );
    }

    #[test]
    fn created_then_renamed_file_is_created_at_the_new_name() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(
            event(EventKind::Create(CreateKind::File), &["download.part"]),
            &[],
            start,
        );
        pending.ingest(rename(RenameMode::Both, &["download.part", "video.mkv"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Created(PathBuf::from("video.mkv"))])
        );
    }

    #[test]
    fn chained_renames_keep_the_original_old_name() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        pending.ingest(rename(RenameMode::Both, &["b.txt", "c.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[renamed("a.txt", "c.txt")])
        );
    }

    #[test]
    fn a_change_of_another_file_leaves_a_rename_chain_together() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(event(EventKind::Create(CreateKind::File), &["other.txt"]), &[], start);
        pending.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        pending.ingest(rename(RenameMode::Both, &["b.txt", "c.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[
                FileChangeEvent::Created(PathBuf::from("other.txt")),
                renamed("a.txt", "c.txt"),
            ])
        );
    }

    #[test]
    fn a_modification_without_a_pending_delete_is_kept_for_a_missing_path() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();
        let modified = EventKind::Modify(ModifyKind::Data(DataChange::Content));

        pending.ingest(event(modified, &["missing.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Modified(PathBuf::from("missing.txt"))])
        );
    }

    #[test]
    fn modification_after_a_rename_keeps_the_rename() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::Both, &["old.txt", "new.txt"]), &[], start);
        pending.ingest(
            event(EventKind::Modify(ModifyKind::Data(DataChange::Content)), &["new.txt"]),
            &[],
            start,
        );

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[renamed("old.txt", "new.txt")])
        );
    }

    #[test]
    fn created_then_modified_file_stays_created() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(event(EventKind::Create(CreateKind::File), &["new.txt"]), &[], start);
        pending.ingest(
            event(EventKind::Modify(ModifyKind::Data(DataChange::Content)), &["new.txt"]),
            &[],
            start,
        );

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Created(PathBuf::from("new.txt"))])
        );
    }

    #[test]
    fn removed_file_becomes_a_delete() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(event(EventKind::Remove(RemoveKind::File), &["gone.txt"]), &[], start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Deleted(PathBuf::from("gone.txt"))])
        );
    }

    #[test]
    fn rename_into_an_excluded_name_becomes_a_delete() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();
        let exclude = vec!["*.tmp".to_string()];

        pending.ingest(rename(RenameMode::Both, &["data.txt", "data.tmp"]), &exclude, start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Deleted(PathBuf::from("data.txt"))])
        );
    }

    #[test]
    fn rename_out_of_an_excluded_name_becomes_a_create() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();
        let exclude = vec!["*.tmp".to_string()];

        pending.ingest(rename(RenameMode::From, &["data.tmp"]), &exclude, start);
        pending.ingest(rename(RenameMode::To, &["data.txt"]), &exclude, start);

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[FileChangeEvent::Created(PathBuf::from("data.txt"))])
        );
    }

    #[test]
    fn rename_with_unknown_side_uses_whether_the_path_exists() {
        let temp = tempfile::tempdir().unwrap();
        let existing = temp.path().join("new.txt");
        std::fs::write(&existing, "contents").unwrap();
        let missing = temp.path().join("old.txt");
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(
            rename(
                RenameMode::Any,
                &[&missing.to_string_lossy(), &existing.to_string_lossy()],
            ),
            &[],
            start,
        );

        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[
                FileChangeEvent::Created(existing.clone()),
                FileChangeEvent::Deleted(missing),
            ])
        );
        assert!(Path::new(&existing).exists());
    }

    #[test]
    fn changes_wait_for_the_debounce_period() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::From, &["old.txt"]), &[], start);
        pending.ingest(event(EventKind::Create(CreateKind::File), &["new.txt"]), &[], start);

        assert!(pending.take_due(start + DEBOUNCE / 2, DEBOUNCE).is_empty());
        assert_eq!(
            take_after_debounce(&mut pending, start),
            describe(&[
                FileChangeEvent::Created(PathBuf::from("new.txt")),
                FileChangeEvent::Deleted(PathBuf::from("old.txt")),
            ])
        );
        assert!(pending.take_due(start + DEBOUNCE * 2, DEBOUNCE).is_empty());
    }

    #[test]
    fn take_all_returns_unpaired_old_names_as_deletes() {
        let mut pending = PendingEvents::new();
        let start = Instant::now();

        pending.ingest(rename(RenameMode::From, &["old.txt"]), &[], start);
        pending.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);

        assert_eq!(
            describe(&pending.take_all()),
            describe(&[
                FileChangeEvent::Deleted(PathBuf::from("old.txt")),
                renamed("a.txt", "b.txt"),
            ])
        );
        assert!(pending.take_all().is_empty());
    }

    #[test]
    fn log_rotation_emits_the_rename_before_the_new_file() {
        let start = Instant::now();
        for number in 0..64 {
            let current = format!("app{number}.log");
            let rotated = format!("app{number}.log.1");
            let mut pending = PendingEvents::new();

            pending.ingest(rename(RenameMode::Both, &[&current, &rotated]), &[], start);
            pending.ingest(event(EventKind::Create(CreateKind::File), &[&current]), &[], start);

            assert_eq!(
                in_order(&pending.take_due(start + DEBOUNCE, DEBOUNCE)),
                in_order(&[
                    renamed(&current, &rotated),
                    FileChangeEvent::Created(PathBuf::from(&current))
                ])
            );
        }
    }

    #[test]
    fn take_all_keeps_the_order_changes_arrived_in() {
        for number in 0..64 {
            let current = format!("app{number}.log");
            let rotated = format!("app{number}.log.1");
            let mut pending = PendingEvents::new();
            let start = Instant::now();

            pending.ingest(rename(RenameMode::Both, &[&current, &rotated]), &[], start);
            pending.ingest(event(EventKind::Create(CreateKind::File), &[&current]), &[], start);

            assert_eq!(
                in_order(&pending.take_all()),
                in_order(&[
                    renamed(&current, &rotated),
                    FileChangeEvent::Created(PathBuf::from(&current))
                ])
            );
        }
    }

    #[test]
    fn rename_then_delete_retains_original_path_across_chains_and_source_reuse() {
        let start = Instant::now();

        // 1. A -> B then Remove(B) must delete A (and B if anything was there).
        let mut simple = PendingEvents::new();
        simple.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        simple.ingest(event(EventKind::Remove(RemoveKind::File), &["b.txt"]), &[], start);
        assert_eq!(
            in_order(&simple.take_due(start + DEBOUNCE, DEBOUNCE)),
            in_order(&[
                FileChangeEvent::Deleted(PathBuf::from("a.txt")),
                FileChangeEvent::Deleted(PathBuf::from("b.txt")),
            ])
        );

        // 2. Create(A) -> A -> B -> Remove(B) must NOT emit Deleted(A) since A was never indexed.
        let mut ephemeral = PendingEvents::new();
        ephemeral.ingest(event(EventKind::Create(CreateKind::File), &["a.txt"]), &[], start);
        ephemeral.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        ephemeral.ingest(event(EventKind::Remove(RemoveKind::File), &["b.txt"]), &[], start);
        assert_eq!(
            in_order(&ephemeral.take_due(start + DEBOUNCE, DEBOUNCE)),
            in_order(&[FileChangeEvent::Deleted(PathBuf::from("b.txt"))])
        );

        // 3. Chained rename A -> B -> C then Remove(C) deletes original A and C.
        let mut chained = PendingEvents::new();
        chained.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        chained.ingest(rename(RenameMode::Both, &["b.txt", "c.txt"]), &[], start);
        chained.ingest(event(EventKind::Remove(RemoveKind::File), &["c.txt"]), &[], start);
        assert_eq!(
            in_order(&chained.take_due(start + DEBOUNCE, DEBOUNCE)),
            in_order(&[
                FileChangeEvent::Deleted(PathBuf::from("a.txt")),
                FileChangeEvent::Deleted(PathBuf::from("c.txt")),
            ])
        );

        // 4. Reuse of A between A -> B and Remove(B): Deleted(A) must precede Created(A).
        let mut reuse_before_delete = PendingEvents::new();
        reuse_before_delete.ingest(rename(RenameMode::Both, &["dir_a", "dir_b"]), &[], start);
        reuse_before_delete.ingest(event(EventKind::Create(CreateKind::File), &["dir_a"]), &[], start);
        reuse_before_delete.ingest(event(EventKind::Remove(RemoveKind::Folder), &["dir_b"]), &[], start);
        assert_eq!(
            in_order(&reuse_before_delete.take_due(start + DEBOUNCE, DEBOUNCE)),
            in_order(&[
                FileChangeEvent::Deleted(PathBuf::from("dir_a")),
                FileChangeEvent::Created(PathBuf::from("dir_a")),
                FileChangeEvent::Deleted(PathBuf::from("dir_b")),
            ])
        );

        // 5. Reuse of A after Remove(B): Deleted(A) and Deleted(B) precede Created(A).
        let mut reuse_after_delete = PendingEvents::new();
        reuse_after_delete.ingest(rename(RenameMode::Both, &["a.txt", "b.txt"]), &[], start);
        reuse_after_delete.ingest(event(EventKind::Remove(RemoveKind::File), &["b.txt"]), &[], start);
        reuse_after_delete.ingest(event(EventKind::Create(CreateKind::File), &["a.txt"]), &[], start);
        assert_eq!(
            in_order(&reuse_after_delete.take_due(start + DEBOUNCE, DEBOUNCE)),
            in_order(&[
                FileChangeEvent::Deleted(PathBuf::from("a.txt")),
                FileChangeEvent::Deleted(PathBuf::from("b.txt")),
                FileChangeEvent::Created(PathBuf::from("a.txt")),
            ])
        );
    }
}

#[cfg(test)]
mod test_rename_pairing_safety {
    use super::*;

    const DEBOUNCE: Duration = Duration::from_millis(100);

    fn rename(mode: RenameMode, paths: &[&str]) -> Event {
        paths
            .iter()
            .fold(Event::new(EventKind::Modify(ModifyKind::Name(mode))), |event, path| {
                event.add_path(PathBuf::from(path))
            })
    }

    fn describe(changes: &[FileChangeEvent]) -> Vec<String> {
        let mut described: Vec<String> = changes.iter().map(ToString::to_string).collect();
        described.sort();
        described
    }

    #[test]
    fn excluded_from_followed_by_included_to_does_not_steal_earlier_directory_from() {
        let mut pending = PendingEvents::new();
        let scope = IndexScope::new(vec!["Z:\\DATA".into()], Vec::new(), vec!["*.tmp".into()]);
        let start = Instant::now();

        pending.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\Projects"]), &scope, start);
        pending.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\download.tmp"]), &scope, start);
        pending.ingest_with_scope(rename(RenameMode::To, &["Z:\\DATA\\movie.mkv"]), &scope, start);

        let changes = pending.take_due(start + DEBOUNCE, DEBOUNCE);
        assert_eq!(
            describe(&changes),
            describe(&[
                FileChangeEvent::Deleted(PathBuf::from("Z:\\DATA\\Projects")),
                FileChangeEvent::Created(PathBuf::from("Z:\\DATA\\movie.mkv")),
            ])
        );
    }

    #[test]
    fn cross_volume_and_cross_root_renames_never_pair() {
        let mut pending = PendingEvents::new();
        let scope = IndexScope::new(
            vec!["/mnt/share_a".into(), "/mnt/share_b".into()],
            Vec::new(),
            Vec::new(),
        );
        let start = Instant::now();

        pending.ingest_with_scope(rename(RenameMode::From, &["/mnt/share_a/folder"]), &scope, start);
        pending.ingest_with_scope(rename(RenameMode::To, &["/mnt/share_b/new.txt"]), &scope, start);

        assert_eq!(
            describe(&pending.take_due(start + DEBOUNCE, DEBOUNCE)),
            describe(&[
                FileChangeEvent::Deleted(PathBuf::from("/mnt/share_a/folder")),
                FileChangeEvent::Created(PathBuf::from("/mnt/share_b/new.txt")),
            ])
        );

        let mut drive_pending = PendingEvents::new();
        let empty_scope = IndexScope::default();
        drive_pending.ingest_with_scope(rename(RenameMode::From, &["X:\\folder"]), &empty_scope, start);
        drive_pending.ingest_with_scope(rename(RenameMode::To, &["Z:\\file.txt"]), &empty_scope, start);

        assert_eq!(
            describe(&drive_pending.take_due(start + DEBOUNCE, DEBOUNCE)),
            describe(&[
                FileChangeEvent::Deleted(PathBuf::from("X:\\folder")),
                FileChangeEvent::Created(PathBuf::from("Z:\\file.txt")),
            ])
        );

        let mut unc_pending = PendingEvents::new();
        unc_pending.ingest_with_scope(rename(RenameMode::From, &[r"\\nas\share1\folder"]), &empty_scope, start);
        unc_pending.ingest_with_scope(rename(RenameMode::To, &[r"\\nas\share2\file.txt"]), &empty_scope, start);

        assert_eq!(
            describe(&unc_pending.take_due(start + DEBOUNCE, DEBOUNCE)),
            describe(&[
                FileChangeEvent::Deleted(PathBuf::from(r"\\nas\share1\folder")),
                FileChangeEvent::Created(PathBuf::from(r"\\nas\share2\file.txt")),
            ])
        );
    }

    #[test]
    fn unpaired_excluded_from_is_silently_discarded() {
        let mut pending = PendingEvents::new();
        let scope = IndexScope::new(vec!["Z:\\DATA".into()], Vec::new(), vec!["*.tmp".into()]);
        let start = Instant::now();

        pending.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\orphan.tmp"]), &scope, start);
        assert!(pending.take_due(start + DEBOUNCE, DEBOUNCE).is_empty());

        pending.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\orphan2.tmp"]), &scope, start);
        assert!(pending.take_all().is_empty());
    }

    #[test]
    fn rename_into_excluded_path_deletes_included_source_and_ignores_excluded_source() {
        let scope = IndexScope::new(vec!["Z:\\DATA".into()], Vec::new(), vec!["*.tmp".into()]);
        let start = Instant::now();

        let mut included_to_excluded = PendingEvents::new();
        included_to_excluded.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\keep.txt"]), &scope, start);
        included_to_excluded.ingest_with_scope(rename(RenameMode::To, &["Z:\\DATA\\keep.tmp"]), &scope, start);
        assert_eq!(
            describe(&included_to_excluded.take_due(start + DEBOUNCE, DEBOUNCE)),
            describe(&[FileChangeEvent::Deleted(PathBuf::from("Z:\\DATA\\keep.txt"))])
        );

        let mut excluded_to_excluded = PendingEvents::new();
        excluded_to_excluded.ingest_with_scope(rename(RenameMode::From, &["Z:\\DATA\\a.tmp"]), &scope, start);
        excluded_to_excluded.ingest_with_scope(rename(RenameMode::To, &["Z:\\DATA\\b.tmp"]), &scope, start);
        assert_eq!(
            describe(&excluded_to_excluded.take_due(start + DEBOUNCE, DEBOUNCE)),
            Vec::<String>::new()
        );
    }
}

#[cfg(test)]
mod test_unavailable_roots {
    use std::fs;

    use cli_tools_common::test_support::TempTree;
    use notify::event::{DataChange, RemoveKind};

    use super::*;

    fn event(kind: EventKind, path: &Path) -> Event {
        Event::new(kind).add_path(path.to_path_buf())
    }

    fn scope_of(root: &Path) -> IndexScope {
        IndexScope::new(vec![root.to_string_lossy().into_owned()], Vec::new(), Vec::new())
    }

    fn described(pending: &mut PendingEvents) -> Vec<String> {
        pending.take_all().iter().map(ToString::to_string).collect()
    }

    /// Ingest a rename half that does not say which side it is, and a late modification of a deleted path.
    fn ingest_missing_path(pending: &mut PendingEvents, root: &Path, kinds: &[EventKind]) {
        for kind in kinds {
            pending.ingest_with_scope(event(*kind, &root.join("directory")), &scope_of(root), Instant::now());
        }
    }

    const RENAME_HALF: [EventKind; 1] = [EventKind::Modify(ModifyKind::Name(RenameMode::Any))];
    const LATE_MODIFICATION: [EventKind; 2] = [
        EventKind::Remove(RemoveKind::Folder),
        EventKind::Modify(ModifyKind::Data(DataChange::Any)),
    ];

    #[test]
    fn missing_path_below_a_missing_root_is_left_to_a_scan() {
        let tree = TempTree::new();
        let root = tree.path().join("gone");

        for kinds in [RENAME_HALF.as_slice(), LATE_MODIFICATION.as_slice()] {
            let mut pending = PendingEvents::new();
            ingest_missing_path(&mut pending, &root, kinds);

            assert!(pending.take_unavailable_root());
            assert!(!pending.take_unavailable_root());
            assert_eq!(described(&mut pending), Vec::<String>::new());
        }
    }

    #[test]
    fn missing_path_below_an_existing_root_is_deleted() {
        let tree = TempTree::new();
        let root = tree.path().join("root");
        fs::create_dir(&root).unwrap();
        let deleted = FileChangeEvent::Deleted(root.join("directory")).to_string();

        for kinds in [RENAME_HALF.as_slice(), LATE_MODIFICATION.as_slice()] {
            let mut pending = PendingEvents::new();
            ingest_missing_path(&mut pending, &root, kinds);

            assert!(!pending.take_unavailable_root());
            assert_eq!(described(&mut pending), std::slice::from_ref(&deleted));
        }
    }
}

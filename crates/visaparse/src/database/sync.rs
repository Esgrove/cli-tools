//! Single-file XML synchronization, source-path detachment, content-record construction, and path presence probes.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_common::mount_root_is_available;
use cli_tools_db::codec::PostcardValue;
use redb::ReadableTable;

use super::{StoredSourcePath, StoredStatementContent, StoredVisaItem, SyncSummary};
use crate::parse::parse_statement_file;
use crate::rules::ProcessingRules;
use crate::types::{ReconciliationWarning, StatementMetadata, VisaItem};

/// Result of checking whether a tracked source file still exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourcePresence {
    Present,
    ConfirmedMissing,
    Inaccessible,
}

/// Synchronize a single XML statement file inside an open write transaction.
pub(super) fn sync_single_file(
    file: &Path,
    rules: &ProcessingRules,
    force_reparse: bool,
    now: i64,
    contents: &mut redb::Table<'_, &str, PostcardValue<StoredStatementContent>>,
    sources: &mut redb::Table<'_, &str, PostcardValue<StoredSourcePath>>,
    summary: &mut SyncSummary,
) -> Result<()> {
    let canonical_path = normalize_source_path(file);
    let source_path_str = canonical_path.to_string_lossy().into_owned();

    let existing_source = sources
        .get(source_path_str.as_str())
        .context("Failed to look up source path in visa_source_paths")?
        .map(|guard| guard.value());

    if !force_reparse
        && let Some(ref source_record) = existing_source
        && file_matches_source(file, source_record)
        && contents
            .get(source_record.content_hash.as_str())
            .context("Failed to verify statement content for unchanged source")?
            .is_some()
    {
        summary.skipped += 1;
        return Ok(());
    }

    let parsed = parse_statement_file(file, rules)?;
    let meta = &parsed.metadata;
    if let Some(declared_cents) = meta.declared_total_cents
        && declared_cents != meta.parsed_total_cents
    {
        summary.warnings.push(ReconciliationWarning::TotalMismatch {
            source_path: source_path_str.clone(),
            invoice_number: meta.invoice_number.clone(),
            declared_cents,
            parsed_cents: meta.parsed_total_cents,
            difference_cents: meta.parsed_total_cents - declared_cents,
        });
    }

    let new_source_record = StoredSourcePath {
        content_hash: meta.content_hash.clone(),
        file_size: meta.file_size,
        modified_time: meta.modified_time,
        modified_time_ns: meta.modified_time_ns,
    };

    let existing_content = contents
        .get(meta.content_hash.as_str())
        .context("Failed to look up statement content by content_hash")?
        .map(|guard| guard.value());

    if let Some(existing_payload) = existing_content {
        sources
            .insert(source_path_str.as_str(), &new_source_record)
            .context("Failed to associate source path with existing statement content")?;

        if let Some(previous_source) = existing_source.as_ref()
            && previous_source.content_hash != meta.content_hash
        {
            detach_source_from_hash(&previous_source.content_hash, &source_path_str, contents, sources)?;
        }

        let was_already_same_hash = existing_source
            .as_ref()
            .is_some_and(|previous| previous.content_hash == meta.content_hash);

        if force_reparse {
            let refreshed = build_stored_content(
                existing_payload.primary_source_path.clone(),
                meta,
                now,
                to_stored_items(&parsed.items),
            );
            contents
                .insert(meta.content_hash.as_str(), &refreshed)
                .context("Failed to refresh statement content on reparse")?;
        }

        if was_already_same_hash {
            if force_reparse {
                summary.updated += 1;
            } else {
                summary.skipped += 1;
            }
        } else {
            summary.duplicates += 1;
            summary.warnings.push(ReconciliationWarning::DuplicateStatement {
                source_path: source_path_str,
                existing_path: existing_payload.primary_source_path,
                content_hash: meta.content_hash.clone(),
            });
        }
        return Ok(());
    }

    let new_content = build_stored_content(source_path_str.clone(), meta, now, to_stored_items(&parsed.items));
    contents
        .insert(meta.content_hash.as_str(), &new_content)
        .context("Failed to insert statement content record")?;
    sources
        .insert(source_path_str.as_str(), &new_source_record)
        .context("Failed to insert source path record")?;

    if let Some(previous_source) = existing_source {
        if previous_source.content_hash != meta.content_hash {
            detach_source_from_hash(&previous_source.content_hash, &source_path_str, contents, sources)?;
        }
        summary.updated += 1;
    } else {
        summary.added += 1;
    }

    Ok(())
}

/// Check whether a tracked source file is present, confirmed missing, or inaccessible.
///
/// A path that is not found counts as missing only while its drive or share is available,
/// since a disconnected one reports every path as not found. Any other I/O error is inaccessible.
pub(super) fn probe_source_presence(path: &Path) -> SourcePresence {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => SourcePresence::Present,
        Ok(_) => SourcePresence::ConfirmedMissing,
        Err(error) if error.kind() == ErrorKind::NotFound && mount_root_is_available(path) => {
            SourcePresence::ConfirmedMissing
        }
        Err(_) => SourcePresence::Inaccessible,
    }
}

/// Canonicalize `path` when possible so relative and absolute references share one key.
///
/// The key is stored and shown in reports, so on Windows it loses the `\\?\` prefix of a canonical path.
pub(super) fn normalize_source_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_path_buf(),
        |canonical| cli_tools_common::without_verbatim_prefix(&canonical),
    )
}

/// Return current Unix epoch seconds.
pub(super) fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
}

/// Reconcile `old_hash` after `detached_path` no longer points to it, promoting a survivor or removing content.
fn detach_source_from_hash(
    old_hash: &str,
    detached_path: &str,
    contents: &mut redb::Table<'_, &str, PostcardValue<StoredStatementContent>>,
    sources: &redb::Table<'_, &str, PostcardValue<StoredSourcePath>>,
) -> Result<()> {
    let mut remaining_paths: Vec<String> = Vec::new();
    for entry in sources
        .iter()
        .context("Failed to scan visa_source_paths during detach")?
    {
        let (key, value) = entry.context("Failed to read visa_source_paths entry during detach")?;
        if value.value().content_hash == old_hash {
            remaining_paths.push(key.value().to_owned());
        }
    }

    if remaining_paths.is_empty() {
        let _ = contents
            .remove(old_hash)
            .context("Failed to remove orphaned statement content after detach")?;
        return Ok(());
    }

    remaining_paths.sort();
    let current = contents
        .get(old_hash)
        .context("Failed to read statement content during detach promotion")?
        .map(|guard| guard.value());
    if let Some(mut record) = current
        && record.primary_source_path == detached_path
        && let Some(promoted) = remaining_paths.first()
    {
        record.primary_source_path.clone_from(promoted);
        contents
            .insert(old_hash, &record)
            .context("Failed to promote surviving source path after detach")?;
    }
    Ok(())
}

/// Convert domain [`VisaItem`] slices into persisted [`StoredVisaItem`] records.
fn to_stored_items(items: &[VisaItem]) -> Vec<StoredVisaItem> {
    items
        .iter()
        .map(|item| StoredVisaItem {
            item_date: item.iso_date(),
            year: i32::from(item.date.year()),
            month: i32::from(item.date.month()),
            raw_name: item.raw_name.clone(),
            normalized_name: item.name.clone(),
            sum_cents: item.sum_cents,
        })
        .collect()
}

/// Build a [`StoredStatementContent`] record from parsed metadata and transaction items.
fn build_stored_content(
    primary_source_path: String,
    meta: &StatementMetadata,
    imported_at: i64,
    items: Vec<StoredVisaItem>,
) -> StoredStatementContent {
    StoredStatementContent {
        primary_source_path,
        invoice_number: meta.invoice_number.clone(),
        period_start: meta.period_start.map(|date| date.strftime("%Y-%m-%d").to_string()),
        period_end: meta.period_end.map(|date| date.strftime("%Y-%m-%d").to_string()),
        statement_year: meta.statement_month.year,
        statement_month: meta.statement_month.month,
        declared_total_cents: meta.declared_total_cents,
        parsed_total_cents: meta.parsed_total_cents,
        card_name: meta.card_name.clone(),
        imported_at,
        items,
    }
}

/// Check whether `file`'s current size and modification timestamp match a stored source path entry.
fn file_matches_source(file: &Path, stored: &StoredSourcePath) -> bool {
    let Ok(metadata) = std::fs::metadata(file) else {
        return false;
    };
    if metadata.len() != stored.file_size {
        return false;
    }
    let Some(stored_secs) = stored.modified_time else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    let Ok(duration) = modified.duration_since(UNIX_EPOCH) else {
        return false;
    };
    let Ok(secs) = i64::try_from(duration.as_secs()) else {
        return false;
    };
    secs == stored_secs && i64::from(duration.subsec_nanos()) == stored.modified_time_ns
}

#[cfg(test)]
mod test_source_path_keys {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn an_existing_file_gets_a_plain_absolute_key() {
        let tree = TempTree::new();
        let statement = tree.file_with("statements/2024/march.xml", "<Finvoice/>");

        let key = normalize_source_path(&statement);

        assert!(key.is_absolute());
        assert!(
            !key.to_string_lossy().starts_with(r"\\?\"),
            "the key is stored and printed, so it must not be a verbatim path: {}",
            key.display()
        );
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "<Finvoice/>");
    }

    #[test]
    fn every_spelling_of_one_file_gets_the_same_key() {
        let tree = TempTree::new();
        let statement = tree.file_with("statements/2024/march.xml", "<Finvoice/>");
        let through_parent = tree.join("statements/2024/../2024/march.xml");

        assert_eq!(
            normalize_source_path(&through_parent),
            normalize_source_path(&statement)
        );
    }

    #[test]
    fn a_missing_file_keeps_its_path() {
        let tree = TempTree::new();
        let missing = tree.join("statements/missing.xml");

        assert_eq!(normalize_source_path(&missing), missing);
    }
}

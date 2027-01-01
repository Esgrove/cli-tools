//! Read-only query, status overview, and statement-metadata projection methods on [`VisaDatabase`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cli_tools_db::store;
use jiff::civil::Date;
use redb::ReadableTable;

use super::sync::normalize_source_path;
use super::{
    DatabaseStatus, LEGACY_V1_HASH_INDEX_TABLE, LEGACY_V1_STATEMENTS_TABLE, LegacyStoredStatement, StoredSourcePath,
    StoredStatementContent, StoredVisaItem, VISA_SOURCE_PATHS_TABLE, VISA_STATEMENT_CONTENT_TABLE, VisaDatabase,
};
use crate::parse::{FilteredStatementData, check_reconciliation};
use crate::rules::ProcessingRules;
use crate::types::{DateFilter, StatementMetadata, StatementMonth, VisaItem};

impl VisaDatabase {
    /// Query stored transactions matching `filter`, re-applying `rules` dynamically to each stored raw name.
    ///
    /// # Errors
    /// Returns an error if querying `redb` or parsing a stored date fails.
    pub fn query_items(&self, filter: &DateFilter, rules: &ProcessingRules) -> Result<Vec<VisaItem>> {
        let read_txn = self.database.begin_read()?;
        if let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)? {
            let mut items = Vec::new();
            for entry in table.iter().context("Failed to iterate visa_statement_content")? {
                let (_, value) = entry.context("Failed to read visa_statement_content entry")?;
                collect_matching_items(&value.value().items, filter, rules, &mut items)?;
            }
            items.sort_unstable();
            return Ok(items);
        }

        let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };
        let mut items = Vec::new();
        for entry in legacy_table.iter().context("Failed to iterate visa_statements")? {
            let (_, value) = entry.context("Failed to read visa_statements entry")?;
            collect_matching_items(&value.value().items, filter, rules, &mut items)?;
        }
        items.sort_unstable();
        Ok(items)
    }

    /// Query stored transactions matching `filter` together with the unique statements that contributed to them.
    ///
    /// When `filter` is empty, every stored statement is returned (including statements with zero items).
    /// When `filter` is active, only statements with at least one matching transaction are returned,
    /// retaining each statement's full unfiltered `parsed_total_cents` and `declared_total_cents`.
    ///
    /// # Errors
    /// Returns an error if querying `redb` or parsing a stored date fails.
    pub fn query_filtered(&self, filter: &DateFilter, rules: &ProcessingRules) -> Result<FilteredStatementData> {
        let read_txn = self.database.begin_read()?;
        let unfiltered = filter.is_empty();
        let mut items = Vec::new();
        let mut statements = Vec::new();

        if let Some(contents) = store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)? {
            let sources = store::open_table_if_exists(&read_txn, VISA_SOURCE_PATHS_TABLE)?;
            for entry in contents.iter().context("Failed to iterate visa_statement_content")? {
                let (key, value) = entry.context("Failed to read visa_statement_content entry")?;
                let content_hash = key.value().to_owned();
                let stored = value.value();
                let before_len = items.len();
                collect_matching_items(&stored.items, filter, rules, &mut items)?;
                if unfiltered || items.len() > before_len {
                    let source_meta = sources
                        .as_ref()
                        .and_then(|table| table.get(stored.primary_source_path.as_str()).ok().flatten())
                        .map(|guard| guard.value());
                    statements.push(statement_metadata_from_content(
                        content_hash,
                        stored,
                        source_meta.as_ref(),
                    ));
                }
            }
        } else if let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? {
            for entry in legacy_table.iter().context("Failed to iterate visa_statements")? {
                let (key, value) = entry.context("Failed to read visa_statements entry")?;
                let source_path = key.value();
                let stored = value.value();
                let before_len = items.len();
                collect_matching_items(&stored.items, filter, rules, &mut items)?;
                if unfiltered || items.len() > before_len {
                    statements.push(statement_metadata_from_legacy(source_path, stored));
                }
            }
        }

        items.sort_unstable();
        sort_statement_metadata(&mut statements);
        Ok(FilteredStatementData { items, statements })
    }

    /// Query stored statement metadata matching `filter`'s year and month bounds.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn query_statements(&self, filter: &DateFilter) -> Result<Vec<StatementMetadata>> {
        let read_txn = self.database.begin_read()?;
        if let Some(contents) = store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)? {
            let sources = store::open_table_if_exists(&read_txn, VISA_SOURCE_PATHS_TABLE)?;
            let mut result = Vec::new();
            for entry in contents.iter().context("Failed to iterate visa_statement_content")? {
                let (key, value) = entry.context("Failed to read visa_statement_content entry")?;
                let content_hash = key.value().to_owned();
                let stored = value.value();
                if !filter.matches_year_month(stored.statement_year, stored.statement_month) {
                    continue;
                }
                let source_meta = sources
                    .as_ref()
                    .and_then(|table| table.get(stored.primary_source_path.as_str()).ok().flatten())
                    .map(|guard| guard.value());
                result.push(statement_metadata_from_content(
                    content_hash,
                    stored,
                    source_meta.as_ref(),
                ));
            }
            sort_statement_metadata(&mut result);
            return Ok(result);
        }

        let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };
        let mut result = Vec::new();
        for entry in legacy_table.iter().context("Failed to iterate visa_statements")? {
            let (key, value) = entry.context("Failed to read visa_statements entry")?;
            let source_path = key.value();
            let stored = value.value();
            if !filter.matches_year_month(stored.statement_year, stored.statement_month) {
                continue;
            }
            result.push(statement_metadata_from_legacy(source_path, stored));
        }
        sort_statement_metadata(&mut result);
        Ok(result)
    }

    /// Return all known canonical source paths associated with `content_hash`, sorted ascending.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn source_paths_for_hash(&self, content_hash: &str) -> Result<Vec<PathBuf>> {
        let read_txn = self.database.begin_read()?;
        if let Some(sources) = store::open_table_if_exists(&read_txn, VISA_SOURCE_PATHS_TABLE)? {
            let mut paths = Vec::new();
            for entry in sources.iter().context("Failed to iterate visa_source_paths")? {
                let (key, value) = entry.context("Failed to read visa_source_paths entry")?;
                if value.value().content_hash == content_hash {
                    paths.push(PathBuf::from(key.value()));
                }
            }
            paths.sort();
            return Ok(paths);
        }

        let Some(hash_index) = store::open_table_if_exists(&read_txn, LEGACY_V1_HASH_INDEX_TABLE)? else {
            return Ok(Vec::new());
        };
        Ok(hash_index
            .get(content_hash)
            .context("Failed to read legacy visa_hash_index")?
            .map_or_default(|guard| vec![PathBuf::from(guard.value())]))
    }

    /// Look up the `content_hash` currently associated with `path`, if any.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn hash_for_source_path(&self, path: &Path) -> Result<Option<String>> {
        let canonical = normalize_source_path(path);
        let canonical_str = canonical.to_string_lossy().into_owned();
        let literal_str = path.to_string_lossy().into_owned();

        let read_txn = self.database.begin_read()?;
        if let Some(sources) = store::open_table_if_exists(&read_txn, VISA_SOURCE_PATHS_TABLE)? {
            if let Some(guard) = sources
                .get(canonical_str.as_str())
                .context("Failed to look up source path in visa_source_paths")?
            {
                return Ok(Some(guard.value().content_hash));
            }
            if literal_str != canonical_str
                && let Some(guard) = sources
                    .get(literal_str.as_str())
                    .context("Failed to look up literal source path in visa_source_paths")?
            {
                return Ok(Some(guard.value().content_hash));
            }
            return Ok(None);
        }

        let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? else {
            return Ok(None);
        };
        if let Some(guard) = legacy_table
            .get(canonical_str.as_str())
            .context("Failed to look up source path in legacy visa_statements")?
        {
            return Ok(Some(guard.value().content_hash));
        }
        if literal_str != canonical_str
            && let Some(guard) = legacy_table
                .get(literal_str.as_str())
                .context("Failed to look up literal source path in legacy visa_statements")?
        {
            return Ok(Some(guard.value().content_hash));
        }
        Ok(None)
    }

    /// Return all distinct transaction years stored in the database, sorted ascending.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn available_years(&self) -> Result<Vec<i32>> {
        let read_txn = self.database.begin_read()?;
        if let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)? {
            let mut years = BTreeSet::new();
            for entry in table.iter().context("Failed to iterate visa_statement_content")? {
                let (_, value) = entry.context("Failed to read visa_statement_content entry")?;
                for item in &value.value().items {
                    years.insert(item.year);
                }
            }
            return Ok(years.into_iter().collect());
        }

        let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };
        let mut years = BTreeSet::new();
        for entry in legacy_table.iter().context("Failed to iterate visa_statements")? {
            let (_, value) = entry.context("Failed to read visa_statements entry")?;
            for item in &value.value().items {
                years.insert(item.year);
            }
        }
        Ok(years.into_iter().collect())
    }

    /// Collect an overview of stored statements, items, date bounds, and reconciliation warnings.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn status(&self) -> Result<DatabaseStatus> {
        let statements = self.query_statements(&DateFilter::default())?;
        let warnings = check_reconciliation(&statements);

        let read_txn = self.database.begin_read()?;
        let mut item_count: usize = 0;
        let mut years = BTreeSet::new();
        let mut earliest_date: Option<String> = None;
        let mut latest_date: Option<String> = None;
        let mut net_total_cents: i64 = 0;

        if let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)? {
            for entry in table.iter().context("Failed to iterate visa_statement_content")? {
                let (_, value) = entry.context("Failed to read visa_statement_content entry")?;
                accumulate_status_items(
                    &value.value().items,
                    &mut item_count,
                    &mut years,
                    &mut earliest_date,
                    &mut latest_date,
                    &mut net_total_cents,
                );
            }
        } else if let Some(legacy_table) = store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)? {
            for entry in legacy_table.iter().context("Failed to iterate visa_statements")? {
                let (_, value) = entry.context("Failed to read visa_statements entry")?;
                accumulate_status_items(
                    &value.value().items,
                    &mut item_count,
                    &mut years,
                    &mut earliest_date,
                    &mut latest_date,
                    &mut net_total_cents,
                );
            }
        }

        Ok(DatabaseStatus {
            statement_count: statements.len(),
            item_count,
            years: years.into_iter().collect(),
            earliest_date,
            latest_date,
            net_total_cents,
            warnings,
        })
    }
}

/// Convert stored items into filtered domain [`VisaItem`] entries applying current `rules`.
fn collect_matching_items(
    stored_items: &[StoredVisaItem],
    filter: &DateFilter,
    rules: &ProcessingRules,
    out: &mut Vec<VisaItem>,
) -> Result<()> {
    for stored_item in stored_items {
        let date = Date::strptime("%Y-%m-%d", &stored_item.item_date)
            .with_context(|| format!("Invalid stored item date: {}", stored_item.item_date))?;
        let name = rules.normalization.normalize(&stored_item.raw_name);
        let category = rules.categories.classify(&name);
        let item = VisaItem::new(
            date,
            stored_item.raw_name.clone(),
            name,
            stored_item.sum_cents,
            category,
        );
        if filter.matches_item(&item) {
            out.push(item);
        }
    }
    Ok(())
}

/// Accumulate status totals and date bounds across stored items.
fn accumulate_status_items(
    stored_items: &[StoredVisaItem],
    item_count: &mut usize,
    years: &mut BTreeSet<i32>,
    earliest_date: &mut Option<String>,
    latest_date: &mut Option<String>,
    net_total_cents: &mut i64,
) {
    for item in stored_items {
        *item_count += 1;
        years.insert(item.year);
        *net_total_cents += item.sum_cents;

        if earliest_date
            .as_deref()
            .is_none_or(|current| item.item_date.as_str() < current)
        {
            *earliest_date = Some(item.item_date.clone());
        }
        if latest_date
            .as_deref()
            .is_none_or(|current| item.item_date.as_str() > current)
        {
            *latest_date = Some(item.item_date.clone());
        }
    }
}

/// Build [`StatementMetadata`] from a v2 content record and its primary source metadata.
fn statement_metadata_from_content(
    content_hash: String,
    stored: StoredStatementContent,
    source_meta: Option<&StoredSourcePath>,
) -> StatementMetadata {
    let parsed_start = stored
        .period_start
        .as_deref()
        .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());
    let parsed_end = stored
        .period_end
        .as_deref()
        .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());

    StatementMetadata {
        source_path: PathBuf::from(stored.primary_source_path),
        content_hash,
        file_size: source_meta.map_or(0, |meta| meta.file_size),
        modified_time: source_meta.and_then(|meta| meta.modified_time),
        modified_time_ns: source_meta.map_or(0, |meta| meta.modified_time_ns),
        invoice_number: stored.invoice_number,
        period_start: parsed_start,
        period_end: parsed_end,
        statement_month: StatementMonth {
            year: stored.statement_year,
            month: stored.statement_month,
        },
        declared_total_cents: stored.declared_total_cents,
        parsed_total_cents: stored.parsed_total_cents,
        card_name: stored.card_name,
    }
}

/// Build [`StatementMetadata`] from a legacy v1 statement row (read-only fallback).
fn statement_metadata_from_legacy(source_path: &str, stored: LegacyStoredStatement) -> StatementMetadata {
    let parsed_start = stored
        .period_start
        .as_deref()
        .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());
    let parsed_end = stored
        .period_end
        .as_deref()
        .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());

    StatementMetadata {
        source_path: PathBuf::from(source_path),
        content_hash: stored.content_hash,
        file_size: stored.file_size,
        modified_time: stored.modified_time,
        modified_time_ns: stored.modified_time_ns,
        invoice_number: stored.invoice_number,
        period_start: parsed_start,
        period_end: parsed_end,
        statement_month: StatementMonth {
            year: stored.statement_year,
            month: stored.statement_month,
        },
        declared_total_cents: stored.declared_total_cents,
        parsed_total_cents: stored.parsed_total_cents,
        card_name: stored.card_name,
    }
}

/// Sort statement metadata deterministically by statement year, month, and primary source path.
fn sort_statement_metadata(statements: &mut [StatementMetadata]) {
    statements.sort_by(|left, right| {
        (left.statement_month.year, left.statement_month.month, &left.source_path).cmp(&(
            right.statement_month.year,
            right.statement_month.month,
            &right.source_path,
        ))
    });
}

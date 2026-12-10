//! Incremental `redb` statement store inside the unified `cli-tools.redb` database.
//!
//! Stores parsed Finvoice XML statement payloads keyed by BLAKE3 `content_hash` in `visa_statement_content`
//! and tracks canonical source file paths independently in `visa_source_paths`.
//! Skips unchanged files on subsequent runs, preserves statements across renames and copies,
//! imports existing rows from a legacy `SQLite` `cli-tools.db` or v1 `redb` tables once on first open,
//! and re-applies current normalization and category rules dynamically when querying stored items.

use std::collections::BTreeSet;
#[cfg(feature = "legacy-sqlite-import")]
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_db::codec::{PostcardValue, StoredValue};
#[cfg(feature = "legacy-sqlite-import")]
use cli_tools_db::legacy_sqlite;
use cli_tools_db::store;
use jiff::civil::Date;
use redb::{Database, ReadOnlyDatabase, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::parse::{FilteredStatementData, check_reconciliation, parse_statement_file};
use crate::rules::ProcessingRules;
use crate::types::{DateFilter, ReconciliationWarning, StatementMetadata, StatementMonth, VisaItem};

/// Schema migration component name in `cli-tools.redb`.
const COMPONENT_NAME: &str = "visaparse";

/// Current schema version for the `visaparse` tables.
const SCHEMA_VERSION: u64 = 2;

/// Legacy v1 statements table keyed by canonical `source_path`.
const LEGACY_V1_STATEMENTS_TABLE: TableDefinition<&str, PostcardValue<LegacyStoredStatement>> =
    TableDefinition::new("visa_statements");

/// Legacy v1 secondary index mapping `content_hash -> source_path`.
const LEGACY_V1_HASH_INDEX_TABLE: TableDefinition<&str, &str> = TableDefinition::new("visa_hash_index");

/// Statement payloads keyed by BLAKE3 `content_hash`.
const VISA_STATEMENT_CONTENT_TABLE: TableDefinition<&str, PostcardValue<StoredStatementContent>> =
    TableDefinition::new("visa_statement_content");

/// Known canonical source file associations keyed by `source_path`.
const VISA_SOURCE_PATHS_TABLE: TableDefinition<&str, PostcardValue<StoredSourcePath>> =
    TableDefinition::new("visa_source_paths");

/// `redb` handle for `visaparse` tables stored inside `cli-tools.redb`.
pub struct VisaDatabase {
    backend: DatabaseBackend,
}

/// Counts and reconciliation warnings produced by one `sync_files` operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncSummary {
    /// New statements inserted into the database.
    pub added: usize,
    /// Existing statements updated because their content changed or `--reparse` was requested.
    pub updated: usize,
    /// Unchanged statements skipped without re-parsing XML.
    pub skipped: usize,
    /// Duplicate source paths associated with an already stored content hash.
    pub duplicates: usize,
    /// Reconciliation warnings recorded during sync.
    pub warnings: Vec<ReconciliationWarning>,
}

/// High-level summary of stored statements and transactions in `cli-tools.redb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DatabaseStatus {
    /// Number of distinct stored statements.
    pub statement_count: usize,
    /// Total number of stored transaction rows.
    pub item_count: usize,
    /// Distinct transaction years present in ascending order.
    pub years: Vec<i32>,
    /// Earliest transaction date formatted as `"YYYY-MM-DD"`, if any.
    pub earliest_date: Option<String>,
    /// Latest transaction date formatted as `"YYYY-MM-DD"`, if any.
    pub latest_date: Option<String>,
    /// Net sum across all stored transactions in integer cents.
    pub net_total_cents: i64,
    /// Reconciliation warnings across all stored statements.
    pub warnings: Vec<ReconciliationWarning>,
}

/// Persisted statement payload keyed by `content_hash`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredStatementContent {
    primary_source_path: String,
    invoice_number: Option<String>,
    period_start: Option<String>,
    period_end: Option<String>,
    statement_year: i32,
    statement_month: i32,
    declared_total_cents: Option<i64>,
    parsed_total_cents: i64,
    card_name: Option<String>,
    imported_at: i64,
    items: Vec<StoredVisaItem>,
}

/// Persisted canonical source file association pointing at a [`StoredStatementContent`] hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSourcePath {
    content_hash: String,
    file_size: u64,
    modified_time: Option<i64>,
    modified_time_ns: i64,
}

/// Legacy v1 persisted statement record kept for in-place v1-to-v2 migration and read-only fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyStoredStatement {
    content_hash: String,
    file_size: u64,
    modified_time: Option<i64>,
    modified_time_ns: i64,
    invoice_number: Option<String>,
    period_start: Option<String>,
    period_end: Option<String>,
    statement_year: i32,
    statement_month: i32,
    declared_total_cents: Option<i64>,
    parsed_total_cents: i64,
    card_name: Option<String>,
    imported_at: i64,
    items: Vec<StoredVisaItem>,
}

/// Persisted representation of one transaction row embedded inside a [`StoredStatementContent`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredVisaItem {
    item_date: String,
    year: i32,
    month: i32,
    raw_name: String,
    normalized_name: String,
    sum_cents: i64,
}

/// Underlying `redb` handle for read-write or read-only access.
enum DatabaseBackend {
    ReadWrite(Database),
    ReadOnly(ReadOnlyDatabase),
}

/// Result of checking whether a tracked source file still exists on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourcePresence {
    Present,
    ConfirmedMissing,
    Inaccessible,
}

impl VisaDatabase {
    /// Open (or create) the default unified `cli-tools.redb` and ensure `visaparse` tables exist.
    ///
    /// # Errors
    /// Returns an error if the database path cannot be resolved, opened, or migrated.
    pub fn open_default() -> Result<Self> {
        let path = store::database_path()?;
        Self::open_at(&path)
    }

    /// Open (or create) a `redb` database at `path` and ensure `visaparse` tables exist.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated.
    pub fn open_at(path: &Path) -> Result<Self> {
        let resolved = store::resolve_unified_database_paths(path, &[])?;
        if !resolved.destination.exists() && !resolved.legacy_sources.is_empty() {
            cli_tools_db::locks::ensure_no_active_legacy_workers(&resolved.legacy_sources)?;
        }
        let database = store::open_at(&resolved.destination)?;
        #[cfg(feature = "legacy-sqlite-import")]
        let legacy_paths = resolved.legacy_sources;
        #[cfg(not(feature = "legacy-sqlite-import"))]
        let legacy_paths: Vec<PathBuf> = Vec::new();
        ensure_schema(&database, &legacy_paths)?;
        Ok(Self {
            backend: DatabaseBackend::ReadWrite(database),
        })
    }

    /// Open an in-memory `redb` database with the `visaparse` schema initialized.
    ///
    /// # Errors
    /// Returns an error if creating or migrating the in-memory database fails.
    pub fn open_in_memory() -> Result<Self> {
        let database = store::open_in_memory()?;
        ensure_schema(&database, &[])?;
        Ok(Self {
            backend: DatabaseBackend::ReadWrite(database),
        })
    }

    /// Open the default unified `cli-tools.redb` in read-only mode, returning `Ok(None)` if it does not exist.
    ///
    /// # Errors
    /// Returns an error if the path cannot be resolved or an existing database cannot be opened.
    pub fn open_read_only_default() -> Result<Option<Self>> {
        let path = store::database_path()?;
        Self::open_read_only_at(&path)
    }

    /// Open a `redb` database at `path` in read-only mode, returning `Ok(None)` if it does not exist.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only_at(path: &Path) -> Result<Option<Self>> {
        let resolved = store::resolve_unified_database_paths(path, &[])?;
        Ok(store::open_read_only_at(&resolved.destination)?.map(|database| Self {
            backend: DatabaseBackend::ReadOnly(database),
        }))
    }

    /// Incrementally synchronize XML statement files into `visa_statement_content` and `visa_source_paths`.
    ///
    /// Unchanged files matching `(file_size, modified_time, modified_time_ns)` are skipped
    /// without reading XML unless `force_reparse` is true.
    /// Files whose content matches an already stored BLAKE3 hash at another path are recorded
    /// as additional source associations for that payload and reported as duplicates.
    ///
    /// # Errors
    /// Returns an error if reading, parsing, or writing to `redb` fails.
    pub fn sync_files(
        &mut self,
        files: &[PathBuf],
        rules: &ProcessingRules,
        force_reparse: bool,
    ) -> Result<SyncSummary> {
        let mut summary = SyncSummary::default();
        let now = current_unix_timestamp();

        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin visaparse sync write transaction")?;

        {
            let mut contents = write_txn
                .open_table(VISA_STATEMENT_CONTENT_TABLE)
                .context("Failed to open visa_statement_content table")?;
            let mut sources = write_txn
                .open_table(VISA_SOURCE_PATHS_TABLE)
                .context("Failed to open visa_source_paths table")?;

            for file in files {
                sync_single_file(
                    file,
                    rules,
                    force_reparse,
                    now,
                    &mut contents,
                    &mut sources,
                    &mut summary,
                )?;
            }
        }

        write_txn
            .commit()
            .context("Failed to commit visaparse sync transaction")?;
        Ok(summary)
    }

    /// Query stored transactions matching `filter`, re-applying `rules` dynamically to each stored raw name.
    ///
    /// # Errors
    /// Returns an error if querying `redb` or parsing a stored date fails.
    pub fn query_items(&self, filter: &DateFilter, rules: &ProcessingRules) -> Result<Vec<VisaItem>> {
        let read_txn = self.begin_read()?;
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
        let read_txn = self.begin_read()?;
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
        let read_txn = self.begin_read()?;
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
        let read_txn = self.begin_read()?;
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

        let read_txn = self.begin_read()?;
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
        let read_txn = self.begin_read()?;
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

        let read_txn = self.begin_read()?;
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

    /// Delete stored statements whose known source files are all confirmed missing on disk.
    ///
    /// When a statement has multiple known source paths, missing paths are detached
    /// and a surviving copy is promoted to primary without losing statement data.
    /// Permission denied or other I/O errors are not treated as proof of absence.
    ///
    /// # Errors
    /// Returns an error if querying or deleting rows fails.
    pub fn prune_missing_statements(&mut self) -> Result<usize> {
        self.prune_missing_statements_with(probe_source_presence)
    }

    /// Delete every stored statement and transaction from the database, returning removed statement count.
    ///
    /// # Errors
    /// Returns an error if deleting rows fails.
    pub fn clear_all(&mut self) -> Result<usize> {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin clear_all transaction")?;
        let removed_count = {
            let mut contents = write_txn
                .open_table(VISA_STATEMENT_CONTENT_TABLE)
                .context("Failed to open visa_statement_content table")?;
            let mut sources = write_txn
                .open_table(VISA_SOURCE_PATHS_TABLE)
                .context("Failed to open visa_source_paths table")?;

            let content_keys: Vec<String> = contents
                .iter()
                .context("Failed to iterate visa_statement_content")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect visa_statement_content keys")?;
            let source_keys: Vec<String> = sources
                .iter()
                .context("Failed to iterate visa_source_paths")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect visa_source_paths keys")?;

            let count = content_keys.len();
            for key in content_keys {
                let _ = contents
                    .remove(key.as_str())
                    .context("Failed to remove statement content during clear_all")?;
            }
            for key in source_keys {
                let _ = sources
                    .remove(key.as_str())
                    .context("Failed to remove source path during clear_all")?;
            }
            count
        };

        write_txn.commit().context("Failed to commit clear_all transaction")?;
        Ok(removed_count)
    }

    /// Inspect whether legacy `visaparse` `SQLite` state is waiting to migrate into the
    /// default unified `cli-tools.redb` database without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if database paths cannot be resolved or inspected.
    pub fn pending_migration_default() -> Result<Option<store::PendingMigrationInfo>> {
        let path = store::database_path()?;
        Self::pending_migration_at(&path)
    }

    /// Inspect whether legacy `visaparse` `SQLite` state is waiting to migrate at `path`
    /// without creating or mutating any files.
    ///
    /// # Errors
    /// Returns an error if database paths cannot be resolved or inspected.
    pub fn pending_migration_at(path: &Path) -> Result<Option<store::PendingMigrationInfo>> {
        store::pending_unified_component_migration(path, &[], COMPONENT_NAME, &["visa_statements", "visa_items"])
    }

    /// Prune missing statements using a caller-supplied path presence probe.
    fn prune_missing_statements_with<F>(&self, mut probe: F) -> Result<usize>
    where
        F: FnMut(&Path) -> SourcePresence,
    {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin prune_missing_statements transaction")?;
        let removed_statements = {
            let mut contents = write_txn
                .open_table(VISA_STATEMENT_CONTENT_TABLE)
                .context("Failed to open visa_statement_content table")?;
            let mut sources = write_txn
                .open_table(VISA_SOURCE_PATHS_TABLE)
                .context("Failed to open visa_source_paths table")?;

            let mut missing_sources: Vec<(String, String)> = Vec::new();
            let mut affected_hashes: BTreeSet<String> = BTreeSet::new();
            let mut surviving_present_by_hash: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            let mut surviving_inaccessible_by_hash: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();

            for entry in sources.iter().context("Failed to iterate visa_source_paths")? {
                let (key, value) = entry.context("Failed to read visa_source_paths entry")?;
                let path_str = key.value().to_owned();
                let hash = value.value().content_hash;
                match probe(Path::new(&path_str)) {
                    SourcePresence::Present => {
                        surviving_present_by_hash.entry(hash).or_default().push(path_str);
                    }
                    SourcePresence::Inaccessible => {
                        surviving_inaccessible_by_hash.entry(hash).or_default().push(path_str);
                    }
                    SourcePresence::ConfirmedMissing => {
                        affected_hashes.insert(hash.clone());
                        missing_sources.push((path_str, hash));
                    }
                }
            }

            for (path_str, _) in &missing_sources {
                let _ = sources
                    .remove(path_str.as_str())
                    .context("Failed to remove missing source path")?;
            }

            let mut removed_content_count = 0usize;
            for hash in affected_hashes {
                let next_primary = surviving_present_by_hash
                    .get_mut(&hash)
                    .and_then(|paths| {
                        paths.sort();
                        paths.first().cloned()
                    })
                    .or_else(|| {
                        surviving_inaccessible_by_hash.get_mut(&hash).and_then(|paths| {
                            paths.sort();
                            paths.first().cloned()
                        })
                    });

                if let Some(promoted_path) = next_primary {
                    let current = contents
                        .get(hash.as_str())
                        .context("Failed to read statement content during prune promotion")?
                        .map(|guard| guard.value());
                    if let Some(mut record) = current
                        && record.primary_source_path != promoted_path
                    {
                        record.primary_source_path = promoted_path;
                        contents
                            .insert(hash.as_str(), &record)
                            .context("Failed to promote surviving source path during prune")?;
                    }
                } else if contents
                    .remove(hash.as_str())
                    .context("Failed to remove orphaned statement content during prune")?
                    .is_some()
                {
                    removed_content_count += 1;
                }
            }
            removed_content_count
        };

        write_txn
            .commit()
            .context("Failed to commit prune_missing_statements transaction")?;
        Ok(removed_statements)
    }

    /// Begin a read transaction against the underlying database.
    fn begin_read(&self) -> Result<ReadTransaction> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => database.begin_read(),
            DatabaseBackend::ReadOnly(database) => database.begin_read(),
        }
        .context("Failed to begin read transaction on visaparse database")
    }

    /// Return a writable database reference or an error if opened read-only.
    fn require_writable(&self) -> Result<&Database> {
        match &self.backend {
            DatabaseBackend::ReadWrite(database) => Ok(database),
            DatabaseBackend::ReadOnly(_) => anyhow::bail!("VisaDatabase was opened read-only"),
        }
    }
}

impl StoredValue for StoredStatementContent {
    const TYPE_NAME: &'static str = "cli_tools_visaparse::StoredStatementContent";
}

impl StoredValue for StoredSourcePath {
    const TYPE_NAME: &'static str = "cli_tools_visaparse::StoredSourcePath";
}

impl StoredValue for LegacyStoredStatement {
    const TYPE_NAME: &'static str = "cli_tools_visaparse::StoredStatement";
}

/// Ensure v2 `visaparse` tables exist, importing legacy `SQLite` or migrating v1 `redb` rows once.
fn ensure_schema(database: &Database, legacy_paths: &[PathBuf]) -> Result<()> {
    store::migrate_component(
        database,
        COMPONENT_NAME,
        SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version == 0 {
                #[cfg(feature = "legacy-sqlite-import")]
                {
                    cli_tools_db::locks::ensure_no_active_legacy_workers(legacy_paths)?;
                    let mut contents = write_txn
                        .open_table(VISA_STATEMENT_CONTENT_TABLE)
                        .context("Failed to create visa_statement_content table")?;
                    let mut sources = write_txn
                        .open_table(VISA_SOURCE_PATHS_TABLE)
                        .context("Failed to create visa_source_paths table")?;

                    let authoritative = cli_tools_db::legacy_sqlite::select_authoritative_legacy_sources(
                        legacy_paths,
                        COMPONENT_NAME,
                        &["visa_statements", "visa_items"],
                    )?;
                    for legacy_path in &authoritative {
                        import_legacy_sqlite_file(legacy_path, &mut contents, &mut sources)?;
                    }
                }
                #[cfg(not(feature = "legacy-sqlite-import"))]
                {
                    let _ = legacy_paths;
                    let _ = write_txn
                        .open_table(VISA_STATEMENT_CONTENT_TABLE)
                        .context("Failed to create visa_statement_content table")?;
                    let _ = write_txn
                        .open_table(VISA_SOURCE_PATHS_TABLE)
                        .context("Failed to create visa_source_paths table")?;
                }
            } else if current_version < 2 {
                migrate_v1_redb_tables(write_txn)?;
            }
            Ok(())
        },
    )
}

/// Migrate existing v1 `visa_statements` / `visa_hash_index` records into v2 tables in place.
fn migrate_v1_redb_tables(write_txn: &redb::WriteTransaction) -> Result<()> {
    let legacy_rows: Vec<(String, LegacyStoredStatement)> = {
        let mut rows = Vec::new();
        if let Ok(legacy_table) = write_txn.open_table(LEGACY_V1_STATEMENTS_TABLE) {
            for entry in legacy_table
                .iter()
                .context("Failed to iterate v1 visa_statements during v2 migration")?
            {
                let (key, value) = entry.context("Failed to read v1 visa_statements entry")?;
                rows.push((key.value().to_owned(), value.value()));
            }
        }
        rows
    };

    {
        let mut contents = write_txn
            .open_table(VISA_STATEMENT_CONTENT_TABLE)
            .context("Failed to create visa_statement_content table during v2 migration")?;
        let mut sources = write_txn
            .open_table(VISA_SOURCE_PATHS_TABLE)
            .context("Failed to create visa_source_paths table during v2 migration")?;

        for (source_path, legacy) in legacy_rows {
            if contents
                .get(legacy.content_hash.as_str())
                .context("Failed to check visa_statement_content during v2 migration")?
                .is_none()
            {
                let content = StoredStatementContent {
                    primary_source_path: source_path.clone(),
                    invoice_number: legacy.invoice_number,
                    period_start: legacy.period_start,
                    period_end: legacy.period_end,
                    statement_year: legacy.statement_year,
                    statement_month: legacy.statement_month,
                    declared_total_cents: legacy.declared_total_cents,
                    parsed_total_cents: legacy.parsed_total_cents,
                    card_name: legacy.card_name,
                    imported_at: legacy.imported_at,
                    items: legacy.items,
                };
                contents
                    .insert(legacy.content_hash.as_str(), &content)
                    .context("Failed to insert migrated statement content")?;
            }

            let source_record = StoredSourcePath {
                content_hash: legacy.content_hash,
                file_size: legacy.file_size,
                modified_time: legacy.modified_time,
                modified_time_ns: legacy.modified_time_ns,
            };
            sources
                .insert(source_path.as_str(), &source_record)
                .context("Failed to insert migrated source path")?;
        }
    }

    let _ = write_txn
        .delete_table(LEGACY_V1_STATEMENTS_TABLE)
        .context("Failed to remove migrated v1 visa_statements table")?;
    let _ = write_txn
        .delete_table(LEGACY_V1_HASH_INDEX_TABLE)
        .context("Failed to remove migrated v1 visa_hash_index table")?;
    Ok(())
}

/// Synchronize a single XML statement file inside an open write transaction.
fn sync_single_file(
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

/// Import `visa_statements` and `visa_items` rows from a legacy `SQLite` database file into v2 `redb` tables.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_sqlite_file(
    legacy_path: &Path,
    contents_table: &mut redb::Table<'_, &str, PostcardValue<StoredStatementContent>>,
    sources_table: &mut redb::Table<'_, &str, PostcardValue<StoredSourcePath>>,
) -> Result<()> {
    let Some(connection) = legacy_sqlite::open_legacy_read_only(legacy_path)? else {
        return Ok(());
    };
    if !legacy_sqlite::table_exists(&connection, "visa_statements")? {
        return Ok(());
    }

    let mut items_by_statement = load_legacy_visa_items(&connection, legacy_path)?;

    let mut stmt_query = connection
        .prepare(
            "SELECT id, source_path, content_hash, file_size, modified_time, modified_time_ns,
                    invoice_number, period_start, period_end, statement_year, statement_month,
                    declared_total_cents, parsed_total_cents, card_name, imported_at
             FROM visa_statements",
        )
        .with_context(|| {
            format!(
                "Failed to prepare legacy visa_statements query on {}",
                legacy_path.display()
            )
        })?;
    let stmt_rows = stmt_query
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                LegacyStoredStatement {
                    content_hash: row.get(2)?,
                    file_size: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    modified_time: row.get(4)?,
                    modified_time_ns: row.get(5)?,
                    invoice_number: row.get(6)?,
                    period_start: row.get(7)?,
                    period_end: row.get(8)?,
                    statement_year: row.get(9)?,
                    statement_month: row.get(10)?,
                    declared_total_cents: row.get(11)?,
                    parsed_total_cents: row.get(12)?,
                    card_name: row.get(13)?,
                    imported_at: row.get(14)?,
                    items: Vec::new(),
                },
            ))
        })
        .with_context(|| format!("Failed to read legacy visa_statements from {}", legacy_path.display()))?;

    for row in stmt_rows {
        let (id, source_path, record) = row.context("Failed to decode legacy visa_statements row")?;

        if sources_table
            .get(source_path.as_str())
            .context("Failed to check existing source path during legacy import")?
            .is_some()
        {
            continue;
        }

        if contents_table
            .get(record.content_hash.as_str())
            .context("Failed to check existing content hash during legacy import")?
            .is_none()
        {
            let content = StoredStatementContent {
                primary_source_path: source_path.clone(),
                invoice_number: record.invoice_number,
                period_start: record.period_start,
                period_end: record.period_end,
                statement_year: record.statement_year,
                statement_month: record.statement_month,
                declared_total_cents: record.declared_total_cents,
                parsed_total_cents: record.parsed_total_cents,
                card_name: record.card_name,
                imported_at: record.imported_at,
                items: items_by_statement.remove(&id).unwrap_or_default(),
            };
            contents_table
                .insert(record.content_hash.as_str(), &content)
                .context("Failed to insert legacy statement content")?;
        }

        let source_record = StoredSourcePath {
            content_hash: record.content_hash,
            file_size: record.file_size,
            modified_time: record.modified_time,
            modified_time_ns: record.modified_time_ns,
        };
        sources_table
            .insert(source_path.as_str(), &source_record)
            .context("Failed to insert legacy source path")?;
    }

    Ok(())
}

/// Load legacy `visa_items` grouped by `statement_id` from a `SQLite` connection.
#[cfg(feature = "legacy-sqlite-import")]
fn load_legacy_visa_items(
    connection: &legacy_sqlite::rusqlite::Connection,
    legacy_path: &Path,
) -> Result<HashMap<i64, Vec<StoredVisaItem>>> {
    let mut items_by_statement: HashMap<i64, Vec<StoredVisaItem>> = HashMap::new();
    if !legacy_sqlite::table_exists(connection, "visa_items")? {
        return Ok(items_by_statement);
    }

    let mut item_query = connection
        .prepare(
            "SELECT statement_id, item_date, year, month, raw_name, normalized_name, sum_cents
             FROM visa_items
             ORDER BY statement_id ASC, row_index ASC",
        )
        .with_context(|| format!("Failed to prepare legacy visa_items query on {}", legacy_path.display()))?;
    let item_rows = item_query
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                StoredVisaItem {
                    item_date: row.get(1)?,
                    year: row.get(2)?,
                    month: row.get(3)?,
                    raw_name: row.get(4)?,
                    normalized_name: row.get(5)?,
                    sum_cents: row.get(6)?,
                },
            ))
        })
        .with_context(|| format!("Failed to read legacy visa_items from {}", legacy_path.display()))?;

    for row in item_rows {
        let (statement_id, item) = row.context("Failed to decode legacy visa_items row")?;
        items_by_statement.entry(statement_id).or_default().push(item);
    }
    Ok(items_by_statement)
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

/// Check whether a tracked source file is present, confirmed missing, or inaccessible due to an I/O error.
fn probe_source_presence(path: &Path) -> SourcePresence {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => SourcePresence::Present,
        Ok(_) => SourcePresence::ConfirmedMissing,
        Err(error) if error.kind() == ErrorKind::NotFound => SourcePresence::ConfirmedMissing,
        Err(_) => SourcePresence::Inaccessible,
    }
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

/// Canonicalize `path` when possible so relative and absolute references share one key.
fn normalize_source_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Return current Unix epoch seconds.
fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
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
mod test_visa_database {
    use std::collections::BTreeMap;

    use cli_tools_common::test_support::TempTree;

    use super::*;
    use crate::rules::{CategoryRules, NormalizationRules};

    fn sample_xml(period_end: &str, line: &str, total: &str) -> String {
        format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<Finvoice>\n",
                "  <InvoiceDetails>\n",
                "    <InvoicingPeriodEndDate Format=\"CCYYMMDD\">{period_end}</InvoicingPeriodEndDate>\n",
                "    <InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier=\"EUR\">{total}</InvoiceTotalVatIncludedAmount>\n",
                "  </InvoiceDetails>\n",
                "  <SpecificationDetails>\n",
                "    <SpecificationFreeText>{line}</SpecificationFreeText>\n",
                "  </SpecificationDetails>\n",
                "</Finvoice>\n",
            ),
            period_end = period_end,
            line = line,
            total = total,
        )
    }

    #[test]
    fn skips_unchanged_updates_changed_and_deduplicates_identical_files() {
        let tree = TempTree::new();
        let feb_path = tree.file_with(
            "2024/feb.xml",
            sample_xml("20240229", "05.02. Osto K-MARKET KAMPPI  25,50", "25,50"),
        );
        let duplicate_path = tree.file_with(
            "backup/feb_copy.xml",
            sample_xml("20240229", "05.02. Osto K-MARKET KAMPPI  25,50", "25,50"),
        );
        let rules = ProcessingRules::default();
        let mut database = VisaDatabase::open_in_memory().unwrap();

        let first = database
            .sync_files(&[feb_path.clone(), duplicate_path.clone()], &rules, false)
            .unwrap();
        assert_eq!(first.added, 1);
        assert_eq!(first.duplicates, 1);
        assert_eq!(first.updated, 0);
        assert_eq!(first.skipped, 0);
        assert!(matches!(
            first.warnings.as_slice(),
            [ReconciliationWarning::DuplicateStatement { .. }]
        ));

        let hash = database.hash_for_source_path(&feb_path).unwrap().unwrap();
        assert_eq!(
            database.hash_for_source_path(&duplicate_path).unwrap().as_deref(),
            Some(hash.as_str())
        );
        let mut expected_paths = vec![normalize_source_path(&feb_path), normalize_source_path(&duplicate_path)];
        expected_paths.sort();
        assert_eq!(database.source_paths_for_hash(&hash).unwrap(), expected_paths);

        // Second sync with unchanged file skips without reparsing.
        let second = database
            .sync_files(std::slice::from_ref(&feb_path), &rules, false)
            .unwrap();
        assert_eq!(second.skipped, 1);
        assert_eq!(second.added, 0);
        assert_eq!(second.updated, 0);

        // Updating content on disk triggers an update and leaves duplicate_path owning the original statement.
        std::fs::write(
            &feb_path,
            sample_xml("20240229", "05.02. Osto WOLT OY FINLAND  42,00", "42,00"),
        )
        .unwrap();
        let third = database
            .sync_files(std::slice::from_ref(&feb_path), &rules, false)
            .unwrap();
        assert_eq!(third.updated, 1);
        assert_eq!(third.added, 0);

        let items = database.query_items(&DateFilter::default(), &rules).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items.iter().map(|item| item.sum_cents).sum::<i64>(), 6_750);
    }

    #[test]
    fn rename_import_and_prune_preserves_statement_and_promotes_new_path() {
        let tree = TempTree::new();
        let db_path = tree.join("cli-tools.redb");
        let original = tree.file_with(
            "2024/original.xml",
            sample_xml("20240331", "10.03. Osto K-MARKET KAMPPI  33,40", "33,40"),
        );
        let renamed = tree.join("2024/renamed.xml");
        let rules = ProcessingRules::default();

        let hash = {
            let mut db = VisaDatabase::open_at(&db_path).unwrap();
            let first = db.sync_files(std::slice::from_ref(&original), &rules, false).unwrap();
            assert_eq!(first.added, 1);
            let hash = db.hash_for_source_path(&original).unwrap().unwrap();

            std::fs::rename(&original, &renamed).unwrap();
            let second = db.sync_files(std::slice::from_ref(&renamed), &rules, false).unwrap();
            assert_eq!(second.duplicates, 1);
            assert_eq!(
                db.hash_for_source_path(&renamed).unwrap().as_deref(),
                Some(hash.as_str())
            );

            // Prune detaches the missing original and promotes renamed without deleting the statement.
            assert_eq!(db.prune_missing_statements().unwrap(), 0);
            hash
        };

        // Reopen from disk to confirm durability and both index directions.
        let reopened = VisaDatabase::open_at(&db_path).unwrap();
        let status = reopened.status().unwrap();
        assert_eq!(status.statement_count, 1);
        assert_eq!(status.item_count, 1);
        assert_eq!(status.net_total_cents, 3_340);

        let statements = reopened.query_statements(&DateFilter::default()).unwrap();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].source_path, normalize_source_path(&renamed));
        assert_eq!(reopened.hash_for_source_path(&original).unwrap(), None);
        assert_eq!(
            reopened.hash_for_source_path(&renamed).unwrap().as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(
            reopened.source_paths_for_hash(&hash).unwrap(),
            vec![normalize_source_path(&renamed)]
        );
    }

    #[test]
    fn two_copies_promote_survivor_on_original_delete_and_remove_only_when_last_copy_missing() {
        let tree = TempTree::new();
        let xml = sample_xml("20240430", "12.04. Osto ALEPA  19,90", "19,90");
        let copy_one = tree.file_with("a/apr.xml", &xml);
        let copy_two = tree.file_with("b/apr_backup.xml", &xml);
        let rules = ProcessingRules::default();

        let mut db = VisaDatabase::open_in_memory().unwrap();
        let sync = db
            .sync_files(&[copy_one.clone(), copy_two.clone()], &rules, false)
            .unwrap();
        assert_eq!(sync.added, 1);
        assert_eq!(sync.duplicates, 1);
        let hash = db.hash_for_source_path(&copy_one).unwrap().unwrap();

        // Delete original copy -> survivor is promoted and statement remains.
        std::fs::remove_file(&copy_one).unwrap();
        assert_eq!(db.prune_missing_statements().unwrap(), 0);
        assert_eq!(db.status().unwrap().statement_count, 1);
        assert_eq!(db.status().unwrap().net_total_cents, 1_990);
        assert_eq!(db.hash_for_source_path(&copy_one).unwrap(), None);
        assert_eq!(
            db.source_paths_for_hash(&hash).unwrap(),
            vec![normalize_source_path(&copy_two)]
        );
        assert_eq!(
            db.query_statements(&DateFilter::default()).unwrap()[0].source_path,
            normalize_source_path(&copy_two)
        );

        // Delete final copy -> content is now removed.
        std::fs::remove_file(&copy_two).unwrap();
        assert_eq!(db.prune_missing_statements().unwrap(), 1);
        assert_eq!(db.status().unwrap().statement_count, 0);
        assert_eq!(db.status().unwrap().item_count, 0);
        assert_eq!(db.source_paths_for_hash(&hash).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn overwriting_statement_b_with_statement_a_detaches_and_removes_b_atomically() {
        let tree = TempTree::new();
        let xml_a = sample_xml("20240531", "02.05. Osto K-MARKET  15,00", "15,00");
        let xml_b = sample_xml("20240630", "03.06. Osto WOLT  45,00", "45,00");
        let path_a = tree.file_with("a.xml", &xml_a);
        let path_b = tree.file_with("b.xml", &xml_b);
        let rules = ProcessingRules::default();

        let mut db = VisaDatabase::open_in_memory().unwrap();
        let initial = db.sync_files(&[path_a.clone(), path_b.clone()], &rules, false).unwrap();
        assert_eq!(initial.added, 2);
        let hash_a = db.hash_for_source_path(&path_a).unwrap().unwrap();
        let hash_b = db.hash_for_source_path(&path_b).unwrap().unwrap();
        assert_ne!(hash_a, hash_b);
        assert_eq!(db.status().unwrap().net_total_cents, 6_000);

        // Overwrite B with A's bytes and sync B.
        std::fs::write(&path_b, &xml_a).unwrap();
        let overwrite = db.sync_files(std::slice::from_ref(&path_b), &rules, false).unwrap();
        assert_eq!(overwrite.duplicates, 1);

        // B's old content is gone, only A's payload remains, and both paths point to hash_a.
        let status = db.status().unwrap();
        assert_eq!(status.statement_count, 1);
        assert_eq!(status.item_count, 1);
        assert_eq!(status.net_total_cents, 1_500);
        assert_eq!(
            db.hash_for_source_path(&path_b).unwrap().as_deref(),
            Some(hash_a.as_str())
        );
        assert_eq!(db.source_paths_for_hash(&hash_b).unwrap(), Vec::<PathBuf>::new());
        let mut expected_a_paths = vec![normalize_source_path(&path_a), normalize_source_path(&path_b)];
        expected_a_paths.sort();
        assert_eq!(db.source_paths_for_hash(&hash_a).unwrap(), expected_a_paths);

        // Reparsing path_a refreshes content without duplicating rows or breaking aliases.
        let reparse = db.sync_files(std::slice::from_ref(&path_a), &rules, true).unwrap();
        assert_eq!(reparse.updated, 1);
        assert_eq!(db.status().unwrap().statement_count, 1);
        assert_eq!(db.source_paths_for_hash(&hash_a).unwrap(), expected_a_paths);
    }

    #[test]
    fn prune_does_not_remove_inaccessible_sources_and_sync_rolls_back_on_error() {
        let tree = TempTree::new();
        let xml_ok = tree.file_with("ok.xml", sample_xml("20240731", "01.07. Osto ALEPA  11,00", "11,00"));
        let xml_new = tree.file_with("new.xml", sample_xml("20240831", "01.08. Osto PRISMA  22,00", "22,00"));
        let xml_bad = tree.file_with("bad.xml", "<Finvoice><broken");
        let rules = ProcessingRules::default();

        let mut db = VisaDatabase::open_in_memory().unwrap();
        db.sync_files(std::slice::from_ref(&xml_ok), &rules, false).unwrap();
        let ok_hash = db.hash_for_source_path(&xml_ok).unwrap().unwrap();

        // Inaccessible (e.g. permission denied / unmounted drive I/O error) must NOT be pruned.
        assert_eq!(
            db.prune_missing_statements_with(|_| SourcePresence::Inaccessible)
                .unwrap(),
            0
        );
        assert_eq!(db.status().unwrap().statement_count, 1);
        assert_eq!(db.status().unwrap().net_total_cents, 1_100);
        assert_eq!(
            db.source_paths_for_hash(&ok_hash).unwrap(),
            vec![normalize_source_path(&xml_ok)]
        );

        // A failing file in a sync batch must roll back earlier files in the same transaction.
        let err = db.sync_files(&[xml_new.clone(), xml_bad], &rules, false);
        assert!(err.is_err());
        assert_eq!(db.status().unwrap().statement_count, 1);
        assert_eq!(db.status().unwrap().net_total_cents, 1_100);
        assert_eq!(db.hash_for_source_path(&xml_new).unwrap(), None);
    }

    #[test]
    fn migrates_v1_redb_records_in_place_without_original_xml_or_extra_aliases() {
        let tree = TempTree::new();
        let db_path = tree.join("cli-tools.redb");

        // Seed a genuine v1 redb schema with a non-existent original source path.
        {
            let raw = store::open_at(&db_path).unwrap();
            store::migrate_component(&raw, COMPONENT_NAME, 1, |write_txn, _| {
                let mut statements = write_txn.open_table(LEGACY_V1_STATEMENTS_TABLE)?;
                let mut hash_index = write_txn.open_table(LEGACY_V1_HASH_INDEX_TABLE)?;
                let legacy = LegacyStoredStatement {
                    content_hash: "v1hash123".to_string(),
                    file_size: 456,
                    modified_time: Some(1_700_000_000),
                    modified_time_ns: 0,
                    invoice_number: Some("INV-V1".to_string()),
                    period_start: Some("2024-01-01".to_string()),
                    period_end: Some("2024-01-31".to_string()),
                    statement_year: 2024,
                    statement_month: 1,
                    declared_total_cents: Some(3_450),
                    parsed_total_cents: 3_450,
                    card_name: Some("Visa".to_string()),
                    imported_at: 1_700_000_000,
                    items: vec![StoredVisaItem {
                        item_date: "2024-01-15".to_string(),
                        year: 2024,
                        month: 1,
                        raw_name: "K-MARKET KAMPPI".to_string(),
                        normalized_name: "K-MARKET".to_string(),
                        sum_cents: 3_450,
                    }],
                };
                statements.insert("/offline/v1_jan.xml", &legacy)?;
                hash_index.insert("v1hash123", "/offline/v1_jan.xml")?;
                Ok(())
            })
            .unwrap();
        }

        // Open with v2: migrates in place without requiring /offline/v1_jan.xml to exist.
        let migrated = VisaDatabase::open_at(&db_path).unwrap();
        let status = migrated.status().unwrap();
        assert_eq!(status.statement_count, 1);
        assert_eq!(status.item_count, 1);
        assert_eq!(status.net_total_cents, 3_450);
        assert_eq!(
            migrated.source_paths_for_hash("v1hash123").unwrap(),
            vec![PathBuf::from("/offline/v1_jan.xml")]
        );
        assert_eq!(
            migrated
                .hash_for_source_path(Path::new("/offline/v1_jan.xml"))
                .unwrap()
                .as_deref(),
            Some("v1hash123")
        );
    }

    #[test]
    fn re_applies_custom_rules_dynamically_and_filters_multi_year_data() {
        let tree = TempTree::new();
        let xml_2024 = tree.file_with(
            "2024.xml",
            sample_xml("20240630", "10.06. Osto SPECIAL COFFEE SHOP  12,50", "12,50"),
        );
        let xml_2025 = tree.file_with(
            "2025.xml",
            sample_xml("20250630", "15.06. Osto K-MARKET HELSINKI  30,00", "30,00"),
        );

        let mut database = VisaDatabase::open_in_memory().unwrap();
        database
            .sync_files(&[xml_2024, xml_2025], &ProcessingRules::default(), false)
            .unwrap();

        assert_eq!(database.available_years().unwrap(), vec![2024, 2025]);

        let mut custom_categories = BTreeMap::new();
        custom_categories.insert("Coffee".to_string(), vec!["ROASTERY".to_string()]);
        let updated_rules = ProcessingRules {
            normalization: NormalizationRules::with_extensions(
                &[],
                &[("SPECIAL COFFEE".to_string(), "ROASTERY".to_string())],
                &[],
            ),
            categories: CategoryRules::with_overrides(&custom_categories),
            filter_prefixes: Vec::new(),
        };

        let only_2024 = DateFilter {
            years: vec![2024],
            ..DateFilter::default()
        };
        let items = database.query_items(&only_2024, &updated_rules).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "ROASTERY");
        assert_eq!(items[0].category, "Coffee");

        // query_filtered returns only the statement contributing to the matched item,
        // while an empty filter returns all stored statements.
        let filtered_coffee = database
            .query_filtered(
                &DateFilter {
                    categories: vec!["Coffee".to_string()],
                    ..DateFilter::default()
                },
                &updated_rules,
            )
            .unwrap();
        assert_eq!(filtered_coffee.items.len(), 1);
        assert_eq!(filtered_coffee.statements.len(), 1);
        assert_eq!(filtered_coffee.statements[0].parsed_total_cents, 1_250);

        let unfiltered = database.query_filtered(&DateFilter::default(), &updated_rules).unwrap();
        assert_eq!(unfiltered.items.len(), 2);
        assert_eq!(unfiltered.statements.len(), 2);
    }

    #[test]
    fn read_only_open_prune_and_clear_work_cleanly() {
        let tree = TempTree::new();
        let db_path = tree.join("cli-tools.redb");
        assert!(VisaDatabase::open_read_only_at(&db_path).unwrap().is_none());

        let xml_path = tree.file_with(
            "jan.xml",
            sample_xml("20240131", "10.01. Osto K-MARKET  10,00", "10,00"),
        );
        {
            let mut writable = VisaDatabase::open_at(&db_path).unwrap();
            writable
                .sync_files(std::slice::from_ref(&xml_path), &ProcessingRules::default(), false)
                .unwrap();
        }

        let read_only = VisaDatabase::open_read_only_at(&db_path).unwrap().unwrap();
        let status = read_only.status().unwrap();
        assert_eq!(status.statement_count, 1);
        assert_eq!(status.item_count, 1);
        assert_eq!(status.net_total_cents, 1_000);
        drop(read_only);

        std::fs::remove_file(&xml_path).unwrap();
        let mut writable = VisaDatabase::open_at(&db_path).unwrap();
        assert_eq!(writable.prune_missing_statements().unwrap(), 1);
        assert_eq!(writable.status().unwrap().statement_count, 0);

        let xml_path_two = tree.file_with("feb.xml", sample_xml("20240229", "10.02. Osto ALEPA  5,00", "5,00"));
        writable
            .sync_files(&[xml_path_two], &ProcessingRules::default(), false)
            .unwrap();
        assert_eq!(writable.clear_all().unwrap(), 1);
        assert_eq!(writable.status().unwrap().item_count, 0);
    }

    #[cfg(feature = "legacy-sqlite-import")]
    #[test]
    fn migrates_legacy_sqlite_statements_and_items_once() {
        let tree = TempTree::new();
        let legacy_path = tree.join("cli-tools.db");
        let redb_path = tree.join("cli-tools.redb");

        let legacy = legacy_sqlite::rusqlite::Connection::open(&legacy_path).unwrap();
        legacy
            .execute_batch(
                r"
                CREATE TABLE visa_statements (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_path TEXT NOT NULL UNIQUE,
                    content_hash TEXT NOT NULL UNIQUE,
                    file_size INTEGER NOT NULL,
                    modified_time INTEGER,
                    modified_time_ns INTEGER NOT NULL DEFAULT 0,
                    invoice_number TEXT,
                    period_start TEXT,
                    period_end TEXT,
                    statement_year INTEGER NOT NULL,
                    statement_month INTEGER NOT NULL,
                    declared_total_cents INTEGER,
                    parsed_total_cents INTEGER NOT NULL,
                    card_name TEXT,
                    imported_at INTEGER NOT NULL
                );
                CREATE TABLE visa_items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    statement_id INTEGER NOT NULL,
                    row_index INTEGER NOT NULL,
                    item_date TEXT NOT NULL,
                    year INTEGER NOT NULL,
                    month INTEGER NOT NULL,
                    raw_name TEXT NOT NULL,
                    normalized_name TEXT NOT NULL,
                    sum_cents INTEGER NOT NULL
                );
                INSERT INTO visa_statements (
                    id, source_path, content_hash, file_size, modified_time, modified_time_ns,
                    invoice_number, period_start, period_end, statement_year, statement_month,
                    declared_total_cents, parsed_total_cents, card_name, imported_at
                ) VALUES (
                    1, '/statements/2024_feb.xml', 'deadbeef', 123, 1700000000, 0,
                    'INV-1', '2024-02-01', '2024-02-29', 2024, 2,
                    2550, 2550, 'Gold', 1700000000
                );
                INSERT INTO visa_items (
                    statement_id, row_index, item_date, year, month, raw_name, normalized_name, sum_cents
                ) VALUES (
                    1, 0, '2024-02-05', 2024, 2, 'K-MARKET KAMPPI', 'K-MARKET', 2550
                );
                ",
            )
            .unwrap();
        drop(legacy);

        let database = VisaDatabase::open_at(&redb_path).unwrap();
        let status = database.status().unwrap();
        assert_eq!(status.statement_count, 1);
        assert_eq!(status.item_count, 1);
        assert_eq!(status.net_total_cents, 2_550);
        assert_eq!(status.years, vec![2024]);
        assert!(legacy_path.is_file());
    }

    fn seed_v1_redb_database(db_path: &Path) {
        let raw = store::open_at(db_path).unwrap();
        store::migrate_component(&raw, COMPONENT_NAME, 1, |write_txn, _current| {
            let mut legacy = write_txn.open_table(LEGACY_V1_STATEMENTS_TABLE).unwrap();
            let mut hash_index = write_txn.open_table(LEGACY_V1_HASH_INDEX_TABLE).unwrap();

            let feb_statement = LegacyStoredStatement {
                content_hash: "hash-feb".to_string(),
                file_size: 100,
                modified_time: Some(10),
                modified_time_ns: 0,
                invoice_number: Some("INV-FEB".to_string()),
                period_start: Some("2024-02-01".to_string()),
                period_end: Some("2024-02-29".to_string()),
                statement_year: 2024,
                statement_month: 2,
                declared_total_cents: Some(2500),
                parsed_total_cents: 2500,
                card_name: None,
                imported_at: 100,
                items: vec![
                    StoredVisaItem {
                        item_date: "2024-02-15".to_string(),
                        year: 2024,
                        month: 2,
                        raw_name: "K-MARKET".to_string(),
                        normalized_name: "K-MARKET".to_string(),
                        sum_cents: 1500,
                    },
                    StoredVisaItem {
                        item_date: "2024-02-03".to_string(),
                        year: 2024,
                        month: 2,
                        raw_name: "PRISMA".to_string(),
                        normalized_name: "PRISMA".to_string(),
                        sum_cents: 1000,
                    },
                ],
            };
            let jan_statement = LegacyStoredStatement {
                content_hash: "hash-jan".to_string(),
                file_size: 90,
                modified_time: Some(10),
                modified_time_ns: 0,
                invoice_number: Some("INV-JAN".to_string()),
                period_start: Some("2024-01-01".to_string()),
                period_end: Some("2024-01-31".to_string()),
                statement_year: 2024,
                statement_month: 1,
                declared_total_cents: Some(500),
                parsed_total_cents: 500,
                card_name: None,
                imported_at: 100,
                items: vec![StoredVisaItem {
                    item_date: "2024-01-20".to_string(),
                    year: 2024,
                    month: 1,
                    raw_name: "ALKO".to_string(),
                    normalized_name: "ALKO".to_string(),
                    sum_cents: 500,
                }],
            };
            legacy.insert("/statements/feb.xml", &feb_statement).unwrap();
            legacy.insert("/statements/jan.xml", &jan_statement).unwrap();
            hash_index.insert("hash-feb", "/statements/feb.xml").unwrap();
            hash_index.insert("hash-jan", "/statements/jan.xml").unwrap();
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn v1_read_only_fallback_and_v2_in_place_upgrade_preserve_queries_and_remove_legacy_tables() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("cli-tools.redb");
        seed_v1_redb_database(&db_path);

        // Read-only v1 queries filter statements, sort metadata, and look up hashes accurately.
        let read_only = VisaDatabase::open_read_only_at(&db_path).unwrap().unwrap();
        let rules = ProcessingRules::default();
        let feb_filter = DateFilter {
            from: Some(StatementMonth { year: 2024, month: 2 }),
            to: Some(StatementMonth { year: 2024, month: 2 }),
            ..DateFilter::default()
        };
        let filtered = read_only.query_filtered(&feb_filter, &rules).unwrap();
        assert_eq!(filtered.items.len(), 2);
        assert_eq!(filtered.statements.len(), 1);
        assert_eq!(filtered.statements[0].statement_month.month, 2);

        let statements = read_only.query_statements(&feb_filter).unwrap();
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].invoice_number.as_deref(), Some("INV-FEB"));

        let all_statements = read_only.query_statements(&DateFilter::default()).unwrap();
        assert_eq!(all_statements.len(), 2);
        assert_eq!(all_statements[0].statement_month.month, 1);
        assert_eq!(all_statements[1].statement_month.month, 2);

        assert_eq!(
            read_only
                .hash_for_source_path(Path::new("/statements/feb.xml"))
                .unwrap()
                .as_deref(),
            Some("hash-feb")
        );
        assert_eq!(
            read_only
                .hash_for_source_path(Path::new("/statements/missing.xml"))
                .unwrap(),
            None
        );

        let status = read_only.status().unwrap();
        assert_eq!(status.earliest_date.as_deref(), Some("2024-01-20"));
        assert_eq!(status.latest_date.as_deref(), Some("2024-02-15"));
        drop(read_only);

        // Opening read-write migrates v1 tables into v2 tables and deletes legacy v1 tables.
        let upgraded = VisaDatabase::open_at(&db_path).unwrap();
        assert_eq!(upgraded.status().unwrap().statement_count, 2);
        drop(upgraded);

        let verify = store::open_at(&db_path).unwrap();
        let read_txn = verify.begin_read().unwrap();
        assert!(
            store::open_table_if_exists(&read_txn, VISA_STATEMENT_CONTENT_TABLE)
                .unwrap()
                .is_some()
        );
        assert!(
            store::open_table_if_exists(&read_txn, VISA_SOURCE_PATHS_TABLE)
                .unwrap()
                .is_some()
        );
        assert!(
            store::open_table_if_exists(&read_txn, LEGACY_V1_STATEMENTS_TABLE)
                .unwrap()
                .is_none()
        );
        assert!(
            store::open_table_if_exists(&read_txn, LEGACY_V1_HASH_INDEX_TABLE)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn probe_source_presence_distinguishes_files_directories_missing_and_io_errors() {
        let directory = tempfile::tempdir().unwrap();
        let regular_file = directory.path().join("statement.xml");
        std::fs::write(&regular_file, "<Finvoice/>").unwrap();
        let subdir = directory.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        let missing = directory.path().join("does_not_exist.xml");
        let under_file = regular_file.join("child.xml");

        assert_eq!(probe_source_presence(&regular_file), SourcePresence::Present);
        assert_eq!(probe_source_presence(&subdir), SourcePresence::ConfirmedMissing);
        assert_eq!(probe_source_presence(&missing), SourcePresence::ConfirmedMissing);
        assert_eq!(probe_source_presence(&under_file), SourcePresence::Inaccessible);
    }

    #[test]
    fn sync_skips_multiple_unchanged_files_and_keeps_primary_when_secondary_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("cli-tools.redb");
        let rules = ProcessingRules::default();
        let xml_a = br#"<?xml version="1.0" encoding="ISO-8859-15"?>
<Finvoice Version="3.0"><InvoiceDetails><InvoiceDate Format="CCYYMMDD">20240229</InvoiceDate><InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier="EUR">10,00</InvoiceTotalVatIncludedAmount></InvoiceDetails>
<InvoiceRow><ArticleName>05.02. K-MARKET 10,00</ArticleName></InvoiceRow></Finvoice>"#;
        let xml_b = br#"<?xml version="1.0" encoding="ISO-8859-15"?>
<Finvoice Version="3.0"><InvoiceDetails><InvoiceDate Format="CCYYMMDD">20240331</InvoiceDate><InvoiceTotalVatIncludedAmount AmountCurrencyIdentifier="EUR">20,00</InvoiceTotalVatIncludedAmount></InvoiceDetails>
<InvoiceRow><ArticleName>06.03. PRISMA 20,00</ArticleName></InvoiceRow></Finvoice>"#;

        let path_a = directory.path().join("a.xml");
        let path_b = directory.path().join("b.xml");
        let path_a_copy = directory.path().join("a_copy.xml");
        std::fs::write(&path_a, xml_a).unwrap();
        std::fs::write(&path_b, xml_b).unwrap();
        std::fs::write(&path_a_copy, xml_a).unwrap();

        let mut db = VisaDatabase::open_at(&db_path).unwrap();
        let first = db
            .sync_files(&[path_a.clone(), path_b.clone(), path_a_copy.clone()], &rules, false)
            .unwrap();
        assert_eq!(first.added, 2);
        assert_eq!(first.duplicates, 1);

        let second = db.sync_files(&[path_a.clone(), path_b], &rules, false).unwrap();
        assert_eq!(second.skipped, 2);

        // Overwrite the secondary alias with xml_b; primary of xml_a must stay path_a!
        let hash_a = db.hash_for_source_path(&path_a).unwrap().unwrap();
        std::fs::write(&path_a_copy, xml_b).unwrap();
        let _ = db.sync_files(&[path_a_copy], &rules, true).unwrap();
        let meta_a = db
            .query_statements(&DateFilter::default())
            .unwrap()
            .into_iter()
            .find(|meta| meta.content_hash == hash_a)
            .unwrap();
        assert_eq!(meta_a.source_path, normalize_source_path(&path_a));
    }
}

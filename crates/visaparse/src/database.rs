//! Incremental `redb` statement store inside the unified `cli-tools.redb` database.
//!
//! Stores parsed Finvoice XML statements and transactions in `visa_statements` and `visa_hash_index`,
//! skips unchanged files on subsequent runs, deduplicates identical statements by BLAKE3 hash,
//! imports existing rows from a legacy `cli-tools.db` once on first open,
//! and re-applies current normalization and category rules dynamically when querying stored items.

use std::collections::BTreeSet;
#[cfg(feature = "legacy-sqlite-import")]
use std::collections::HashMap;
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

use crate::parse::{check_reconciliation, parse_statement_file};
use crate::rules::ProcessingRules;
use crate::types::{DateFilter, ReconciliationWarning, StatementMetadata, StatementMonth, VisaItem};

/// Schema migration component name in `cli-tools.redb`.
const COMPONENT_NAME: &str = "visaparse";

/// Current schema version for `visa_statements` and `visa_hash_index`.
const SCHEMA_VERSION: u64 = 1;

/// Statements table keyed by canonical `source_path`, storing metadata and embedded transaction items.
const VISA_STATEMENTS_TABLE: TableDefinition<&str, PostcardValue<StoredStatement>> =
    TableDefinition::new("visa_statements");

/// Secondary index mapping `content_hash -> source_path` for O(1) duplicate detection.
const VISA_HASH_INDEX_TABLE: TableDefinition<&str, &str> = TableDefinition::new("visa_hash_index");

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
    /// Duplicate statements skipped because another path already holds the same content hash.
    pub duplicates: usize,
    /// Reconciliation warnings recorded during sync.
    pub warnings: Vec<ReconciliationWarning>,
}

/// High-level summary of stored statements and transactions in `cli-tools.redb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DatabaseStatus {
    /// Number of stored statement files.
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

/// Persisted representation of one imported credit card statement and its transactions.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredStatement {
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

/// Persisted representation of one transaction row embedded inside a [`StoredStatement`].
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

    /// Incrementally synchronize XML statement files into `visa_statements` and `visa_hash_index`.
    ///
    /// Unchanged files matching `(file_size, modified_time, modified_time_ns)` are skipped
    /// without reading XML unless `force_reparse` is true.
    /// Files whose content matches an already stored BLAKE3 hash at another path are reported
    /// as duplicates and skipped.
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
            let mut statements = write_txn
                .open_table(VISA_STATEMENTS_TABLE)
                .context("Failed to open visa_statements table")?;
            let mut hash_index = write_txn
                .open_table(VISA_HASH_INDEX_TABLE)
                .context("Failed to open visa_hash_index table")?;

            for file in files {
                sync_single_file(
                    file,
                    rules,
                    force_reparse,
                    now,
                    &mut statements,
                    &mut hash_index,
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
        let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut items = Vec::new();
        for entry in table.iter().context("Failed to iterate visa_statements")? {
            let (_, value) = entry.context("Failed to read visa_statements entry")?;
            let statement = value.value();
            for stored_item in &statement.items {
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
                    items.push(item);
                }
            }
        }
        items.sort_unstable();
        Ok(items)
    }

    /// Query stored statement metadata matching `filter`'s year and month bounds.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn query_statements(&self, filter: &DateFilter) -> Result<Vec<StatementMetadata>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut result = Vec::new();
        for entry in table.iter().context("Failed to iterate visa_statements")? {
            let (key, value) = entry.context("Failed to read visa_statements entry")?;
            let source_path = key.value();
            let stored = value.value();

            if !filter.matches_year_month(stored.statement_year, stored.statement_month) {
                continue;
            }

            let parsed_start = stored
                .period_start
                .as_deref()
                .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());
            let parsed_end = stored
                .period_end
                .as_deref()
                .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());

            result.push(StatementMetadata {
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
            });
        }

        result.sort_by(|left, right| {
            (left.statement_month.year, left.statement_month.month, &left.source_path).cmp(&(
                right.statement_month.year,
                right.statement_month.month,
                &right.source_path,
            ))
        });
        Ok(result)
    }

    /// Return all distinct transaction years stored in the database, sorted ascending.
    ///
    /// # Errors
    /// Returns an error if querying `redb` fails.
    pub fn available_years(&self) -> Result<Vec<i32>> {
        let read_txn = self.begin_read()?;
        let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENTS_TABLE)? else {
            return Ok(Vec::new());
        };

        let mut years = BTreeSet::new();
        for entry in table.iter().context("Failed to iterate visa_statements")? {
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
        let Some(table) = store::open_table_if_exists(&read_txn, VISA_STATEMENTS_TABLE)? else {
            return Ok(DatabaseStatus {
                statement_count: statements.len(),
                item_count: 0,
                years: Vec::new(),
                earliest_date: None,
                latest_date: None,
                net_total_cents: 0,
                warnings,
            });
        };

        let mut item_count: usize = 0;
        let mut years = BTreeSet::new();
        let mut earliest_date: Option<String> = None;
        let mut latest_date: Option<String> = None;
        let mut net_total_cents: i64 = 0;

        for entry in table.iter().context("Failed to iterate visa_statements")? {
            let (_, value) = entry.context("Failed to read visa_statements entry")?;
            for item in &value.value().items {
                item_count += 1;
                years.insert(item.year);
                net_total_cents += item.sum_cents;

                if earliest_date
                    .as_deref()
                    .is_none_or(|current| item.item_date.as_str() < current)
                {
                    earliest_date = Some(item.item_date.clone());
                }
                if latest_date
                    .as_deref()
                    .is_none_or(|current| item.item_date.as_str() > current)
                {
                    latest_date = Some(item.item_date.clone());
                }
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

    /// Delete stored statement rows whose source file no longer exists on disk, removing their embedded items.
    ///
    /// # Errors
    /// Returns an error if querying or deleting rows fails.
    pub fn prune_missing_statements(&mut self) -> Result<usize> {
        let write_txn = self
            .require_writable()?
            .begin_write()
            .context("Failed to begin prune_missing_statements transaction")?;
        let removed_count = {
            let mut statements = write_txn
                .open_table(VISA_STATEMENTS_TABLE)
                .context("Failed to open visa_statements table")?;
            let mut hash_index = write_txn
                .open_table(VISA_HASH_INDEX_TABLE)
                .context("Failed to open visa_hash_index table")?;

            let missing: Vec<(String, String)> = {
                let mut entries = Vec::new();
                for entry in statements.iter().context("Failed to iterate visa_statements")? {
                    let (key, value) = entry.context("Failed to read visa_statements entry")?;
                    let path = key.value();
                    if !Path::new(path).is_file() {
                        entries.push((path.to_owned(), value.value().content_hash));
                    }
                }
                entries
            };

            for (path, content_hash) in &missing {
                let _ = statements
                    .remove(path.as_str())
                    .context("Failed to remove missing statement")?;
                let _ = hash_index
                    .remove(content_hash.as_str())
                    .context("Failed to remove missing statement hash")?;
            }
            missing.len()
        };

        write_txn
            .commit()
            .context("Failed to commit prune_missing_statements transaction")?;
        Ok(removed_count)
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
            let mut statements = write_txn
                .open_table(VISA_STATEMENTS_TABLE)
                .context("Failed to open visa_statements table")?;
            let mut hash_index = write_txn
                .open_table(VISA_HASH_INDEX_TABLE)
                .context("Failed to open visa_hash_index table")?;

            let statement_keys: Vec<String> = statements
                .iter()
                .context("Failed to iterate visa_statements")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect visa_statements keys")?;
            let hash_keys: Vec<String> = hash_index
                .iter()
                .context("Failed to iterate visa_hash_index")?
                .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("Failed to collect visa_hash_index keys")?;

            let count = statement_keys.len();
            for key in statement_keys {
                let _ = statements
                    .remove(key.as_str())
                    .context("Failed to remove statement during clear_all")?;
            }
            for key in hash_keys {
                let _ = hash_index
                    .remove(key.as_str())
                    .context("Failed to remove hash index entry during clear_all")?;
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

impl StoredValue for StoredStatement {
    const TYPE_NAME: &'static str = "cli_tools_visaparse::StoredStatement";
}

/// Ensure the `visa_statements` and `visa_hash_index` tables exist and import legacy `SQLite` rows once.
fn ensure_schema(database: &Database, legacy_paths: &[PathBuf]) -> Result<()> {
    store::migrate_component(
        database,
        COMPONENT_NAME,
        SCHEMA_VERSION,
        |write_txn, current_version| {
            if current_version < 1 {
                #[cfg(feature = "legacy-sqlite-import")]
                {
                    cli_tools_db::locks::ensure_no_active_legacy_workers(legacy_paths)?;
                    let mut statements = write_txn
                        .open_table(VISA_STATEMENTS_TABLE)
                        .context("Failed to create visa_statements table")?;
                    let mut hash_index = write_txn
                        .open_table(VISA_HASH_INDEX_TABLE)
                        .context("Failed to create visa_hash_index table")?;

                    let authoritative = cli_tools_db::legacy_sqlite::select_authoritative_legacy_sources(
                        legacy_paths,
                        COMPONENT_NAME,
                        &["visa_statements", "visa_items"],
                    )?;
                    for legacy_path in &authoritative {
                        import_legacy_sqlite_file(legacy_path, &mut statements, &mut hash_index)?;
                    }
                }
                #[cfg(not(feature = "legacy-sqlite-import"))]
                {
                    let _ = legacy_paths;
                    let _ = write_txn
                        .open_table(VISA_STATEMENTS_TABLE)
                        .context("Failed to create visa_statements table")?;
                    let _ = write_txn
                        .open_table(VISA_HASH_INDEX_TABLE)
                        .context("Failed to create visa_hash_index table")?;
                }
            }
            Ok(())
        },
    )
}

/// Synchronize a single XML statement file inside an open write transaction.
fn sync_single_file(
    file: &Path,
    rules: &ProcessingRules,
    force_reparse: bool,
    now: i64,
    statements: &mut redb::Table<'_, &str, PostcardValue<StoredStatement>>,
    hash_index: &mut redb::Table<'_, &str, &str>,
    summary: &mut SyncSummary,
) -> Result<()> {
    let canonical_path = normalize_source_path(file);
    let source_path_str = canonical_path.to_string_lossy().into_owned();

    let existing_by_path = statements
        .get(source_path_str.as_str())
        .context("Failed to look up statement by source_path")?
        .map(|guard| guard.value());

    if !force_reparse
        && let Some(ref existing) = existing_by_path
        && file_matches_statement(file, existing)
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

    let existing_path_for_hash = hash_index
        .get(meta.content_hash.as_str())
        .context("Failed to look up statement by content_hash")?
        .map(|guard| guard.value().to_owned());

    if let Some(existing_path) = existing_path_for_hash {
        if existing_path != source_path_str {
            summary.duplicates += 1;
            summary.warnings.push(ReconciliationWarning::DuplicateStatement {
                source_path: source_path_str,
                existing_path,
                content_hash: meta.content_hash.clone(),
            });
            return Ok(());
        }

        let items = if force_reparse {
            to_stored_items(&parsed.items)
        } else if let Some(existing) = existing_by_path {
            existing.items
        } else {
            to_stored_items(&parsed.items)
        };
        let updated_record = build_stored_statement(meta, now, items);
        statements
            .insert(source_path_str.as_str(), &updated_record)
            .context("Failed to update statement record")?;

        if force_reparse {
            summary.updated += 1;
        } else {
            summary.skipped += 1;
        }
        return Ok(());
    }

    let new_record = build_stored_statement(meta, now, to_stored_items(&parsed.items));
    if let Some(previous) = existing_by_path {
        if previous.content_hash != meta.content_hash {
            let _ = hash_index
                .remove(previous.content_hash.as_str())
                .context("Failed to remove old content_hash index entry")?;
        }
        statements
            .insert(source_path_str.as_str(), &new_record)
            .context("Failed to update statement record")?;
        hash_index
            .insert(meta.content_hash.as_str(), source_path_str.as_str())
            .context("Failed to update content_hash index")?;
        summary.updated += 1;
    } else {
        statements
            .insert(source_path_str.as_str(), &new_record)
            .context("Failed to insert statement record")?;
        hash_index
            .insert(meta.content_hash.as_str(), source_path_str.as_str())
            .context("Failed to insert content_hash index")?;
        summary.added += 1;
    }

    Ok(())
}

/// Import `visa_statements` and `visa_items` rows from a legacy `SQLite` database file into `redb`.
#[cfg(feature = "legacy-sqlite-import")]
fn import_legacy_sqlite_file(
    legacy_path: &Path,
    statements_table: &mut redb::Table<'_, &str, PostcardValue<StoredStatement>>,
    hash_index_table: &mut redb::Table<'_, &str, &str>,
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
                StoredStatement {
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
        let (id, source_path, mut record) = row.context("Failed to decode legacy visa_statements row")?;

        if statements_table
            .get(source_path.as_str())
            .context("Failed to check existing statement during legacy import")?
            .is_some()
            || hash_index_table
                .get(record.content_hash.as_str())
                .context("Failed to check existing hash during legacy import")?
                .is_some()
        {
            continue;
        }

        record.items = items_by_statement.remove(&id).unwrap_or_default();
        statements_table
            .insert(source_path.as_str(), &record)
            .context("Failed to insert legacy visa_statement")?;
        hash_index_table
            .insert(record.content_hash.as_str(), source_path.as_str())
            .context("Failed to insert legacy visa_hash_index")?;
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

/// Build a [`StoredStatement`] record from parsed metadata and transaction items.
fn build_stored_statement(meta: &StatementMetadata, imported_at: i64, items: Vec<StoredVisaItem>) -> StoredStatement {
    StoredStatement {
        content_hash: meta.content_hash.clone(),
        file_size: meta.file_size,
        modified_time: meta.modified_time,
        modified_time_ns: meta.modified_time_ns,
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

/// Check whether `file`'s current size and modification timestamp match a stored statement record.
fn file_matches_statement(file: &Path, stored: &StoredStatement) -> bool {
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
            .sync_files(&[feb_path.clone(), duplicate_path], &rules, false)
            .unwrap();
        assert_eq!(first.added, 1);
        assert_eq!(first.duplicates, 1);
        assert_eq!(first.updated, 0);
        assert_eq!(first.skipped, 0);
        assert!(matches!(
            first.warnings.as_slice(),
            [ReconciliationWarning::DuplicateStatement { .. }]
        ));

        // Second sync with unchanged file skips without reparsing.
        let second = database
            .sync_files(std::slice::from_ref(&feb_path), &rules, false)
            .unwrap();
        assert_eq!(second.skipped, 1);
        assert_eq!(second.added, 0);
        assert_eq!(second.updated, 0);

        // Updating content on disk triggers an update and replaces items cleanly.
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
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "WOLT");
        assert_eq!(items[0].sum_cents, 4_200);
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
}

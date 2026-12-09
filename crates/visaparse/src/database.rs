//! Incremental `SQLite` statement store inside the unified `cli-tools.db` database.
//!
//! Stores parsed Finvoice XML statements and transactions in `visa_statements` and `visa_items`,
//! skips unchanged files on subsequent runs, deduplicates identical statements by BLAKE3 hash,
//! and re-applies current normalization and category rules dynamically when querying stored items.

#![expect(
    clippy::cast_possible_wrap,
    reason = "SQLite stores file sizes, timestamps, and row indices as i64"
)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cli_tools_db::sqlite;
use jiff::civil::Date;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;

use crate::parse::{check_reconciliation, parse_statement_file};
use crate::rules::ProcessingRules;
use crate::types::{DateFilter, ReconciliationWarning, StatementMetadata, StatementMonth, VisaItem};

/// Schema migration component name in `cli-tools.db`.
const COMPONENT_NAME: &str = "visaparse";

/// Current schema version for `visa_statements` and `visa_items`.
const SCHEMA_VERSION: i64 = 1;

/// `SQLite` handle for `visaparse` tables stored inside `cli-tools.db`.
pub struct VisaDatabase {
    connection: Connection,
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

/// High-level summary of stored statements and transactions in `cli-tools.db`.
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

/// Cached file metadata for an already-imported statement path.
struct StoredFileStamp {
    id: i64,
    file_size: u64,
    modified_time: Option<i64>,
    modified_time_ns: i64,
}

impl VisaDatabase {
    /// Open (or create) the default unified `cli-tools.db` and ensure `visaparse` tables exist.
    ///
    /// # Errors
    /// Returns an error if the database path cannot be resolved, opened, or migrated.
    pub fn open_default() -> Result<Self> {
        let mut connection = sqlite::open_default()?;
        ensure_schema(&mut connection)?;
        Ok(Self { connection })
    }

    /// Open (or create) a `SQLite` database at `path` and ensure `visaparse` tables exist.
    ///
    /// # Errors
    /// Returns an error if the database cannot be opened or migrated.
    pub fn open_at(path: &Path) -> Result<Self> {
        let mut connection = sqlite::open_at(path)?;
        ensure_schema(&mut connection)?;
        Ok(Self { connection })
    }

    /// Open an in-memory `SQLite` database with the `visaparse` schema initialized.
    ///
    /// # Errors
    /// Returns an error if creating or migrating the in-memory database fails.
    pub fn open_in_memory() -> Result<Self> {
        let mut connection = sqlite::open_in_memory()?;
        ensure_schema(&mut connection)?;
        Ok(Self { connection })
    }

    /// Open the default unified `cli-tools.db` in read-only mode, returning `Ok(None)` if it does not exist.
    ///
    /// # Errors
    /// Returns an error if the path cannot be resolved or an existing database cannot be opened.
    pub fn open_read_only_default() -> Result<Option<Self>> {
        Ok(sqlite::open_read_only_default()?.map(|connection| Self { connection }))
    }

    /// Open a `SQLite` database at `path` in read-only mode, returning `Ok(None)` if it does not exist.
    ///
    /// # Errors
    /// Returns an error if an existing database cannot be opened.
    pub fn open_read_only_at(path: &Path) -> Result<Option<Self>> {
        Ok(sqlite::open_read_only_at(path)?.map(|connection| Self { connection }))
    }

    /// Incrementally synchronize XML statement files into `visa_statements` and `visa_items`.
    ///
    /// Unchanged files matching `(file_size, modified_time, modified_time_ns)` are skipped
    /// without reading XML unless `force_reparse` is true.
    /// Files whose content matches an already stored BLAKE3 hash at another path are reported
    /// as duplicates and skipped.
    ///
    /// # Errors
    /// Returns an error if reading, parsing, or writing to `SQLite` fails.
    pub fn sync_files(
        &mut self,
        files: &[PathBuf],
        rules: &ProcessingRules,
        force_reparse: bool,
    ) -> Result<SyncSummary> {
        let mut summary = SyncSummary::default();
        let now = current_unix_timestamp();

        let transaction = sqlite::immediate_transaction(&mut self.connection)?;
        for file in files {
            let canonical_path = normalize_source_path(file);
            let source_path_str = canonical_path.to_string_lossy().into_owned();

            let existing_by_path = load_file_stamp(&transaction, &source_path_str)?;
            if !force_reparse
                && let Some(ref stamp) = existing_by_path
                && file_matches_stamp(file, stamp)
            {
                summary.skipped += 1;
                continue;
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

            if let Some((existing_id, existing_path)) = find_statement_by_hash(&transaction, &meta.content_hash)? {
                if existing_path != source_path_str {
                    summary.duplicates += 1;
                    summary.warnings.push(ReconciliationWarning::DuplicateStatement {
                        source_path: source_path_str,
                        existing_path,
                        content_hash: meta.content_hash.clone(),
                    });
                    continue;
                }

                update_statement_row(&transaction, existing_id, &source_path_str, meta, now)?;
                if force_reparse {
                    replace_statement_items(&transaction, existing_id, &parsed.items)?;
                    summary.updated += 1;
                } else {
                    summary.skipped += 1;
                }
                continue;
            }

            if let Some(existing) = existing_by_path {
                update_statement_row(&transaction, existing.id, &source_path_str, meta, now)?;
                replace_statement_items(&transaction, existing.id, &parsed.items)?;
                summary.updated += 1;
            } else {
                let statement_id = insert_statement_row(&transaction, &source_path_str, meta, now)?;
                replace_statement_items(&transaction, statement_id, &parsed.items)?;
                summary.added += 1;
            }
        }
        transaction
            .commit()
            .context("Failed to commit visaparse sync transaction")?;
        Ok(summary)
    }

    /// Query stored transactions matching `filter`, re-applying `rules` dynamically to each stored raw name.
    ///
    /// # Errors
    /// Returns an error if querying `SQLite` or parsing a stored date fails.
    pub fn query_items(&self, filter: &DateFilter, rules: &ProcessingRules) -> Result<Vec<VisaItem>> {
        if !sqlite::table_exists(&self.connection, "main", "visa_items")? {
            return Ok(Vec::new());
        }

        let mut statement = self
            .connection
            .prepare(
                "SELECT item_date, raw_name, sum_cents
                 FROM visa_items
                 ORDER BY item_date ASC, row_index ASC",
            )
            .context("Failed to prepare visa_items query")?;

        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut items = Vec::new();
        for row_result in rows {
            let (date_text, raw_name, sum_cents) = row_result?;
            let date = Date::strptime("%Y-%m-%d", &date_text)
                .with_context(|| format!("Invalid stored item date: {date_text}"))?;
            let name = rules.normalization.normalize(&raw_name);
            let category = rules.categories.classify(&name);
            let item = VisaItem::new(date, raw_name, name, sum_cents, category);
            if filter.matches_item(&item) {
                items.push(item);
            }
        }
        items.sort_unstable();
        Ok(items)
    }

    /// Query stored statement metadata matching `filter`'s year and month bounds.
    ///
    /// # Errors
    /// Returns an error if querying `SQLite` or parsing stored dates fails.
    pub fn query_statements(&self, filter: &DateFilter) -> Result<Vec<StatementMetadata>> {
        if !sqlite::table_exists(&self.connection, "main", "visa_statements")? {
            return Ok(Vec::new());
        }

        let mut statement = self
            .connection
            .prepare(
                "SELECT source_path, content_hash, file_size, modified_time, modified_time_ns,
                        invoice_number, period_start, period_end, statement_year, statement_month,
                        declared_total_cents, parsed_total_cents, card_name
                 FROM visa_statements
                 ORDER BY statement_year ASC, statement_month ASC, source_path ASC",
            )
            .context("Failed to prepare visa_statements query")?;

        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i32>(8)?,
                row.get::<_, i32>(9)?,
                row.get::<_, Option<i64>>(10)?,
                row.get::<_, i64>(11)?,
                row.get::<_, Option<String>>(12)?,
            ))
        })?;

        let mut result = Vec::new();
        for row_result in rows {
            let (
                source_path,
                content_hash,
                file_size,
                modified_time,
                modified_time_ns,
                invoice_number,
                period_start,
                period_end,
                statement_year,
                statement_month,
                declared_total_cents,
                parsed_total_cents,
                card_name,
            ) = row_result?;

            if !filter.matches_year_month(statement_year, statement_month) {
                continue;
            }

            let parsed_start = period_start
                .as_deref()
                .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());
            let parsed_end = period_end
                .as_deref()
                .and_then(|text| Date::strptime("%Y-%m-%d", text).ok());

            result.push(StatementMetadata {
                source_path: PathBuf::from(source_path),
                content_hash,
                file_size: file_size.max(0) as u64,
                modified_time,
                modified_time_ns,
                invoice_number,
                period_start: parsed_start,
                period_end: parsed_end,
                statement_month: StatementMonth {
                    year: statement_year,
                    month: statement_month,
                },
                declared_total_cents,
                parsed_total_cents,
                card_name,
            });
        }
        Ok(result)
    }

    /// Return all distinct transaction years stored in the database, sorted ascending.
    ///
    /// # Errors
    /// Returns an error if querying `SQLite` fails.
    pub fn available_years(&self) -> Result<Vec<i32>> {
        if !sqlite::table_exists(&self.connection, "main", "visa_items")? {
            return Ok(Vec::new());
        }
        let mut statement = self
            .connection
            .prepare("SELECT DISTINCT year FROM visa_items ORDER BY year ASC")
            .context("Failed to query available years")?;
        let years = statement
            .query_map([], |row| row.get::<_, i32>(0))?
            .collect::<rusqlite::Result<Vec<i32>>>()?;
        Ok(years)
    }

    /// Collect an overview of stored statements, items, date bounds, and reconciliation warnings.
    ///
    /// # Errors
    /// Returns an error if querying `SQLite` fails.
    pub fn status(&self) -> Result<DatabaseStatus> {
        let statements = self.query_statements(&DateFilter::default())?;
        let years = self.available_years()?;
        let warnings = check_reconciliation(&statements);

        if !sqlite::table_exists(&self.connection, "main", "visa_items")? {
            return Ok(DatabaseStatus {
                statement_count: statements.len(),
                item_count: 0,
                years,
                earliest_date: None,
                latest_date: None,
                net_total_cents: 0,
                warnings,
            });
        }

        let (item_count, earliest_date, latest_date, net_total_cents): (i64, Option<String>, Option<String>, i64) =
            self.connection.query_row(
                "SELECT COUNT(*), MIN(item_date), MAX(item_date), COALESCE(SUM(sum_cents), 0) FROM visa_items",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;

        Ok(DatabaseStatus {
            statement_count: statements.len(),
            item_count: item_count.max(0) as usize,
            years,
            earliest_date,
            latest_date,
            net_total_cents,
            warnings,
        })
    }

    /// Delete stored statement rows whose source file no longer exists on disk, cascading to their items.
    ///
    /// # Errors
    /// Returns an error if querying or deleting rows fails.
    pub fn prune_missing_statements(&mut self) -> Result<usize> {
        if !sqlite::table_exists(&self.connection, "main", "visa_statements")? {
            return Ok(0);
        }

        let transaction = sqlite::immediate_transaction(&mut self.connection)?;
        let missing_ids: Vec<i64> = {
            let mut query = transaction.prepare("SELECT id, source_path FROM visa_statements")?;
            let rows = query.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?;
            let mut missing = Vec::new();
            for row_result in rows {
                let (id, path) = row_result?;
                if !Path::new(&path).is_file() {
                    missing.push(id);
                }
            }
            missing
        };

        for id in &missing_ids {
            transaction.execute("DELETE FROM visa_statements WHERE id = ?1", params![id])?;
        }
        transaction
            .commit()
            .context("Failed to commit prune_missing_statements transaction")?;
        Ok(missing_ids.len())
    }

    /// Delete every stored statement and transaction from the database, returning removed statement count.
    ///
    /// # Errors
    /// Returns an error if deleting rows fails.
    pub fn clear_all(&mut self) -> Result<usize> {
        if !sqlite::table_exists(&self.connection, "main", "visa_statements")? {
            return Ok(0);
        }
        let transaction = sqlite::immediate_transaction(&mut self.connection)?;
        let removed = transaction.execute("DELETE FROM visa_statements", [])?;
        transaction.commit().context("Failed to commit clear_all transaction")?;
        Ok(removed)
    }
}

/// Ensure the `visa_statements` and `visa_items` schema exists at `SCHEMA_VERSION`.
fn ensure_schema(connection: &mut Connection) -> Result<()> {
    sqlite::migrate_component(connection, COMPONENT_NAME, SCHEMA_VERSION, |transaction, _from| {
        transaction
            .execute_batch(
                r"
                CREATE TABLE IF NOT EXISTS visa_statements (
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

                CREATE TABLE IF NOT EXISTS visa_items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    statement_id INTEGER NOT NULL REFERENCES visa_statements(id) ON DELETE CASCADE,
                    row_index INTEGER NOT NULL,
                    item_date TEXT NOT NULL,
                    year INTEGER NOT NULL,
                    month INTEGER NOT NULL,
                    raw_name TEXT NOT NULL,
                    normalized_name TEXT NOT NULL,
                    sum_cents INTEGER NOT NULL
                );

                CREATE INDEX IF NOT EXISTS idx_visa_items_statement_id ON visa_items(statement_id);
                CREATE INDEX IF NOT EXISTS idx_visa_items_year_month ON visa_items(year, month);
                ",
            )
            .context("Failed to create visaparse database tables")?;
        Ok(())
    })
}

/// Canonicalize `path` when possible so relative and absolute references share one key.
fn normalize_source_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Return current Unix epoch seconds.
fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// Check whether `file`'s current size and modification timestamp match a stored stamp.
fn file_matches_stamp(file: &Path, stamp: &StoredFileStamp) -> bool {
    let Ok(metadata) = std::fs::metadata(file) else {
        return false;
    };
    if metadata.len() != stamp.file_size {
        return false;
    }
    let Some(stored_secs) = stamp.modified_time else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    let Ok(duration) = modified.duration_since(UNIX_EPOCH) else {
        return false;
    };
    duration.as_secs() as i64 == stored_secs && i64::from(duration.subsec_nanos()) == stamp.modified_time_ns
}

/// Look up an existing statement's file stamp by `source_path`.
fn load_file_stamp(transaction: &Transaction<'_>, source_path: &str) -> Result<Option<StoredFileStamp>> {
    transaction
        .query_row(
            "SELECT id, file_size, modified_time, modified_time_ns
             FROM visa_statements WHERE source_path = ?1",
            params![source_path],
            |row| {
                Ok(StoredFileStamp {
                    id: row.get(0)?,
                    file_size: row.get::<_, i64>(1)?.max(0) as u64,
                    modified_time: row.get(2)?,
                    modified_time_ns: row.get(3)?,
                })
            },
        )
        .optional()
        .context("Failed to query visa_statements by path")
}

/// Look up an existing statement `(id, source_path)` by its BLAKE3 content hash.
fn find_statement_by_hash(transaction: &Transaction<'_>, content_hash: &str) -> Result<Option<(i64, String)>> {
    transaction
        .query_row(
            "SELECT id, source_path FROM visa_statements WHERE content_hash = ?1",
            params![content_hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("Failed to query visa_statements by content hash")
}

/// Insert a new `visa_statements` row and return its generated row ID.
fn insert_statement_row(
    transaction: &Transaction<'_>,
    source_path: &str,
    meta: &StatementMetadata,
    imported_at: i64,
) -> Result<i64> {
    let period_start = meta.period_start.map(|date| date.strftime("%Y-%m-%d").to_string());
    let period_end = meta.period_end.map(|date| date.strftime("%Y-%m-%d").to_string());
    transaction.execute(
        "INSERT INTO visa_statements (
            source_path, content_hash, file_size, modified_time, modified_time_ns,
            invoice_number, period_start, period_end, statement_year, statement_month,
            declared_total_cents, parsed_total_cents, card_name, imported_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            source_path,
            meta.content_hash,
            meta.file_size as i64,
            meta.modified_time,
            meta.modified_time_ns,
            meta.invoice_number,
            period_start,
            period_end,
            meta.statement_month.year,
            meta.statement_month.month,
            meta.declared_total_cents,
            meta.parsed_total_cents,
            meta.card_name,
            imported_at,
        ],
    )?;
    Ok(transaction.last_insert_rowid())
}

/// Update an existing `visa_statements` row in place.
fn update_statement_row(
    transaction: &Transaction<'_>,
    id: i64,
    source_path: &str,
    meta: &StatementMetadata,
    imported_at: i64,
) -> Result<()> {
    let period_start = meta.period_start.map(|date| date.strftime("%Y-%m-%d").to_string());
    let period_end = meta.period_end.map(|date| date.strftime("%Y-%m-%d").to_string());
    transaction.execute(
        "UPDATE visa_statements SET
            source_path = ?1,
            content_hash = ?2,
            file_size = ?3,
            modified_time = ?4,
            modified_time_ns = ?5,
            invoice_number = ?6,
            period_start = ?7,
            period_end = ?8,
            statement_year = ?9,
            statement_month = ?10,
            declared_total_cents = ?11,
            parsed_total_cents = ?12,
            card_name = ?13,
            imported_at = ?14
         WHERE id = ?15",
        params![
            source_path,
            meta.content_hash,
            meta.file_size as i64,
            meta.modified_time,
            meta.modified_time_ns,
            meta.invoice_number,
            period_start,
            period_end,
            meta.statement_month.year,
            meta.statement_month.month,
            meta.declared_total_cents,
            meta.parsed_total_cents,
            meta.card_name,
            imported_at,
            id,
        ],
    )?;
    Ok(())
}

/// Replace all `visa_items` rows belonging to `statement_id`.
fn replace_statement_items(transaction: &Transaction<'_>, statement_id: i64, items: &[VisaItem]) -> Result<()> {
    transaction.execute("DELETE FROM visa_items WHERE statement_id = ?1", params![statement_id])?;
    let mut insert = transaction.prepare(
        "INSERT INTO visa_items (
            statement_id, row_index, item_date, year, month, raw_name, normalized_name, sum_cents
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for (row_index, item) in items.iter().enumerate() {
        insert.execute(params![
            statement_id,
            row_index as i64,
            item.iso_date(),
            i32::from(item.date.year()),
            i32::from(item.date.month()),
            item.raw_name,
            item.name,
            item.sum_cents,
        ])?;
    }
    Ok(())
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
        let db_path = tree.join("cli-tools.db");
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
}

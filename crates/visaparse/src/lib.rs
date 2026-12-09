//! Core library for parsing Finvoice XML credit card statements,
//! normalizing and categorizing purchases, reconciling statement totals,
//! and exporting reports.

pub mod database;
pub mod export;
pub mod html_report;
pub mod parse;
pub mod rules;
pub mod stats;
pub mod types;
pub mod xml;

pub use database::{DatabaseStatus, SyncSummary, VisaDatabase};
pub use export::{ReportPaths, report_paths, resolve_report_paths, write_to_csv, write_to_excel};
pub use html_report::{render_html_report, write_html_report};
pub use parse::{
    DeduplicatedStatements, FilteredStatementData, calculate_totals_for_each_name, check_reconciliation,
    deduplicate_statements, discover_xml_files, dj_items, filter_statements, get_xml_files, parse_statement_file,
    parse_statement_files,
};
pub use rules::{
    CategoryRules, DEFAULT_CATEGORY_RULES, DEFAULT_FILTER_PREFIXES, NormalizationRules, ProcessingRules,
    REPLACE_CONTAINS, REPLACE_PAIRS, REPLACE_START, REPLACE_START_PAIRS, format_name,
};
pub use stats::{
    CategoryStats, DjSplitStats, LargestPurchase, MerchantStats, MerchantYoYChange, MonthlyStats, ReconciliationReport,
    RecurringMerchant, SpendingSummary, VisaStatistics, WeekdaySplit, WeekdayStats, YearlyStats, compute_statistics,
};
pub use types::{
    DateFilter, MerchantTotal, ParsedStatement, ReconciliationWarning, StatementMetadata, StatementMonth,
    UNCATEGORIZED, VisaItem, cents_to_euros, extract_trailing_signed_amount, format_cents_dot, format_cents_finnish,
    format_cents_grouped_euro, parse_sum_cents,
};

//! Public data structures returned by [`super::compute_statistics`].

use std::collections::BTreeMap;

use serde::Serialize;

use crate::types::ReconciliationWarning;

/// Complete statistical analysis for a set of credit card transactions and statements.
#[derive(Debug, Clone, Serialize)]
pub struct VisaStatistics {
    /// Headline spending totals, averages, and purchase size distribution.
    pub summary: SpendingSummary,
    /// Chronological per-month breakdown with month-over-month deltas and 3-month rolling average.
    pub monthly: Vec<MonthlyStats>,
    /// Chronological per-year breakdown with year-over-year comparisons.
    pub yearly: Vec<YearlyStats>,
    /// Spending distribution across Monday through Sunday.
    pub weekdays: [WeekdayStats; 7],
    /// Aggregate comparison of Monday..Friday versus Saturday..Sunday spending.
    pub weekday_split: WeekdaySplit,
    /// Per-merchant metrics sorted descending by net spend.
    pub merchants_by_spend: Vec<MerchantStats>,
    /// Per-merchant metrics sorted descending by transaction count.
    pub merchants_by_frequency: Vec<MerchantStats>,
    /// Largest year-over-year merchant spend increases and decreases between the latest two years.
    pub merchant_yoy_movers: Vec<MerchantYoYChange>,
    /// Per-category totals, shares, and monthly series sorted descending by net spend.
    pub categories: Vec<CategoryStats>,
    /// Detected recurring merchants and estimated subscription spend.
    pub recurring: Vec<RecurringMerchant>,
    /// Spending split between DJ-eligible purchases and filtered non-DJ items.
    pub dj_split: DjSplitStats,
    /// Largest individual positive purchases sorted descending by amount.
    pub largest_purchases: Vec<LargestPurchase>,
    /// Reconciliation status and warnings across the included statements.
    pub reconciliation: ReconciliationReport,
}

/// Top-level spending totals, cadence averages, and positive-purchase percentiles.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SpendingSummary {
    /// Signed net spend (`gross_purchases_cents + refunds_total_cents`) in integer cents.
    pub net_total_cents: i64,
    /// Sum of all positive purchase items in integer cents.
    pub gross_purchases_cents: i64,
    /// Signed sum of all negative refund and credit items in integer cents (zero or negative).
    pub refunds_total_cents: i64,
    /// Total number of transactions.
    pub total_count: usize,
    /// Number of positive purchase transactions.
    pub purchase_count: usize,
    /// Number of negative refund transactions.
    pub refund_count: usize,
    /// Count of distinct normalized merchant names.
    pub unique_merchants: usize,
    /// Number of source statements covered.
    pub statement_count: usize,
    /// Number of distinct calendar months with at least one transaction.
    pub active_months: usize,
    /// Earliest transaction date formatted as `"YYYY-MM-DD"`, if any.
    pub earliest_date: Option<String>,
    /// Latest transaction date formatted as `"YYYY-MM-DD"`, if any.
    pub latest_date: Option<String>,
    /// Inclusive number of calendar days from earliest to latest transaction.
    pub span_days: usize,
    /// Mean signed amount across all transactions in integer cents.
    pub average_per_item_cents: i64,
    /// Mean positive purchase amount in integer cents.
    pub average_purchase_cents: i64,
    /// Net spend divided by `span_days` in integer cents.
    pub daily_average_cents: i64,
    /// Net spend divided by active weeks (`span_days / 7.0`) in integer cents.
    pub weekly_average_cents: i64,
    /// Net spend divided by `active_months` in integer cents.
    pub monthly_average_cents: i64,
    /// Smallest positive purchase in integer cents, if any.
    pub min_purchase_cents: Option<i64>,
    /// Largest positive purchase in integer cents, if any.
    pub max_purchase_cents: Option<i64>,
    /// Median positive purchase in integer cents, if any.
    pub median_purchase_cents: Option<i64>,
    /// 90th-percentile positive purchase in integer cents, if any.
    pub p90_purchase_cents: Option<i64>,
    /// 95th-percentile positive purchase in integer cents, if any.
    pub p95_purchase_cents: Option<i64>,
}

/// Monthly spending metrics with month-over-month deltas and 3-month rolling average.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MonthlyStats {
    /// Four-digit calendar year.
    pub year: i32,
    /// Calendar month in `1..=12`.
    pub month: i32,
    /// Formatted `"YYYY-MM"` label.
    pub label: String,
    /// Sum of positive purchases during this month in integer cents.
    pub gross_cents: i64,
    /// Signed sum of refunds during this month in integer cents.
    pub refunds_cents: i64,
    /// Signed net total during this month in integer cents.
    pub net_cents: i64,
    /// Number of transactions during this month.
    pub count: usize,
    /// Change in net cents relative to the previous present month.
    pub mom_delta_cents: Option<i64>,
    /// Percentage change relative to the previous present month when non-zero.
    pub mom_delta_percent: Option<f64>,
    /// Trailing 3-month rolling mean of `net_cents` in integer cents.
    pub rolling_3m_avg_cents: i64,
}

/// Yearly spending metrics with year-over-year comparisons.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct YearlyStats {
    /// Four-digit calendar year.
    pub year: i32,
    /// Sum of positive purchases during this year in integer cents.
    pub gross_cents: i64,
    /// Signed sum of refunds during this year in integer cents.
    pub refunds_cents: i64,
    /// Signed net total during this year in integer cents.
    pub net_cents: i64,
    /// Number of transactions during this year.
    pub count: usize,
    /// Number of active months with transactions during this year.
    pub active_months: usize,
    /// Mean net monthly spend across active months in integer cents.
    pub monthly_average_cents: i64,
    /// Change in net cents relative to the previous present year.
    pub yoy_delta_cents: Option<i64>,
    /// Percentage change relative to the previous present year when non-zero.
    pub yoy_delta_percent: Option<f64>,
}

/// Spending metrics for one day of the week.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WeekdayStats {
    /// Zero-based weekday index (`0 = Monday` .. `6 = Sunday`).
    pub weekday_index: u8,
    /// Full English weekday name.
    pub name: String,
    /// Three-letter weekday abbreviation.
    pub short_name: String,
    /// Signed net spend on this weekday in integer cents.
    pub net_cents: i64,
    /// Number of transactions on this weekday.
    pub count: usize,
    /// Share of total net spend as a percentage (`0.0..=100.0`).
    pub share_percent: f64,
}

/// Weekday versus weekend aggregate spending breakdown.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WeekdaySplit {
    /// Signed net spend Monday through Friday in integer cents.
    pub weekday_cents: i64,
    /// Number of transactions Monday through Friday.
    pub weekday_count: usize,
    /// Weekday share of net spend in percent.
    pub weekday_share_percent: f64,
    /// Signed net spend Saturday and Sunday in integer cents.
    pub weekend_cents: i64,
    /// Number of transactions Saturday and Sunday.
    pub weekend_count: usize,
    /// Weekend share of net spend in percent.
    pub weekend_share_percent: f64,
}

/// Aggregated statistics for one normalized merchant.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MerchantStats {
    /// Normalized merchant name.
    pub name: String,
    /// Assigned spending category.
    pub category: String,
    /// Signed net spend at this merchant in integer cents.
    pub net_cents: i64,
    /// Positive purchase spend at this merchant in integer cents.
    pub gross_cents: i64,
    /// Signed refund sum at this merchant in integer cents.
    pub refunds_cents: i64,
    /// Share of total net spend in percent.
    pub share_percent: f64,
    /// Number of transactions at this merchant.
    pub count: usize,
    /// Mean signed amount per transaction in integer cents.
    pub average_cents: i64,
    /// Smallest transaction amount in integer cents.
    pub min_cents: i64,
    /// Largest transaction amount in integer cents.
    pub max_cents: i64,
    /// Number of distinct months with activity at this merchant.
    pub active_months: usize,
    /// Earliest transaction date (`"YYYY-MM-DD"`).
    pub first_seen: String,
    /// Latest transaction date (`"YYYY-MM-DD"`).
    pub last_seen: String,
}

/// Year-over-year spend change for one merchant between the two latest years.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MerchantYoYChange {
    /// Normalized merchant name.
    pub name: String,
    /// Assigned spending category.
    pub category: String,
    /// Earlier year being compared.
    pub previous_year: i32,
    /// Later year being compared.
    pub current_year: i32,
    /// Net spend in `previous_year` in integer cents.
    pub previous_cents: i64,
    /// Net spend in `current_year` in integer cents.
    pub current_cents: i64,
    /// Signed delta (`current_cents - previous_cents`) in integer cents.
    pub delta_cents: i64,
    /// Percentage delta relative to `previous_cents`, when non-zero.
    pub delta_percent: Option<f64>,
}

/// Aggregated spending metrics for one category.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CategoryStats {
    /// Category label.
    pub name: String,
    /// Signed net spend in integer cents.
    pub net_cents: i64,
    /// Sum of positive purchases in integer cents.
    pub gross_cents: i64,
    /// Signed sum of refunds in integer cents.
    pub refunds_cents: i64,
    /// Share of total net spend in percent.
    pub share_percent: f64,
    /// Total transactions in this category.
    pub count: usize,
    /// Distinct normalized merchants in this category.
    pub merchant_count: usize,
    /// Monthly net spend map keyed by `"YYYY-MM"`.
    pub monthly_net_cents: BTreeMap<String, i64>,
}

/// Detected recurring or subscription merchant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecurringMerchant {
    /// Normalized merchant name.
    pub name: String,
    /// Assigned spending category.
    pub category: String,
    /// Distinct calendar months with charges from this merchant.
    pub distinct_months: usize,
    /// Total number of positive charges observed.
    pub occurrences: usize,
    /// Median individual charge amount in integer cents.
    pub typical_amount_cents: i64,
    /// Total positive spend across all occurrences in integer cents.
    pub total_cents: i64,
    /// Estimated monthly cost (`total_cents / distinct_months`) in integer cents.
    pub estimated_monthly_cents: i64,
    /// Estimated annualized cost (`estimated_monthly_cents * 12`) in integer cents.
    pub estimated_annual_cents: i64,
    /// Earliest charge date (`"YYYY-MM-DD"`).
    pub first_seen: String,
    /// Latest charge date (`"YYYY-MM-DD"`).
    pub last_seen: String,
}

/// Spending split between DJ-eligible purchases and filtered non-DJ items.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct DjSplitStats {
    /// Net spend of DJ-eligible items in integer cents.
    pub dj_net_cents: i64,
    /// Count of DJ-eligible items.
    pub dj_count: usize,
    /// DJ share of total net spend in percent.
    pub dj_share_percent: f64,
    /// Net spend of filtered non-DJ items in integer cents.
    pub non_dj_net_cents: i64,
    /// Count of filtered non-DJ items.
    pub non_dj_count: usize,
    /// Non-DJ share of total net spend in percent.
    pub non_dj_share_percent: f64,
}

/// One notable large positive purchase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LargestPurchase {
    /// Transaction date formatted as `"YYYY-MM-DD"`.
    pub date: String,
    /// Normalized merchant name.
    pub name: String,
    /// Assigned spending category.
    pub category: String,
    /// Purchase amount in integer cents.
    pub sum_cents: i64,
}

/// Statement reconciliation summary combining statement checks and extra sync warnings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReconciliationReport {
    /// Number of statements evaluated.
    pub statement_count: usize,
    /// Statements whose declared total matches the parsed transaction sum.
    pub matched_statements: usize,
    /// Statements whose declared total differs from the parsed transaction sum.
    pub mismatched_statements: usize,
    /// All reconciliation warnings (mismatches, duplicates, missing months).
    pub warnings: Vec<ReconciliationWarning>,
}

//! Multi-year spending statistics, merchant analytics, recurring detection, and reconciliation reporting.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jiff::civil::{Date, Weekday};
use serde::Serialize;

use crate::parse::check_reconciliation;
use crate::rules::ProcessingRules;
use crate::types::{ReconciliationWarning, StatementMetadata, StatementMonth, VisaItem};

/// Default maximum number of largest single purchases kept in `VisaStatistics`.
const MAX_LARGEST_PURCHASES: usize = 25;

/// Default maximum number of year-over-year merchant movers kept in `VisaStatistics`.
const MAX_YOY_MOVERS: usize = 25;

/// Minimum distinct months a merchant must appear in to qualify as recurring.
const RECURRING_MIN_MONTHS: usize = 3;

/// Weekday display labels ordered Monday through Sunday.
const WEEKDAY_NAMES: [(&str, &str); 7] = [
    ("Monday", "Mon"),
    ("Tuesday", "Tue"),
    ("Wednesday", "Wed"),
    ("Thursday", "Thu"),
    ("Friday", "Fri"),
    ("Saturday", "Sat"),
    ("Sunday", "Sun"),
];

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

/// Internal accumulator for one month.
#[derive(Default)]
struct MonthAccumulator {
    gross_cents: i64,
    refunds_cents: i64,
    net_cents: i64,
    count: usize,
}

/// Internal accumulator for one calendar year.
#[derive(Default)]
struct YearAccumulator {
    gross_cents: i64,
    refunds_cents: i64,
    net_cents: i64,
    count: usize,
    months: BTreeSet<i32>,
}

/// Internal accumulator for one merchant.
struct MerchantAccumulator {
    category: String,
    net_cents: i64,
    gross_cents: i64,
    refunds_cents: i64,
    count: usize,
    min_cents: i64,
    max_cents: i64,
    months: BTreeSet<StatementMonth>,
    first_date: Date,
    last_date: Date,
    positive_charges: Vec<(Date, i64)>,
}

/// Internal accumulator for one category.
#[derive(Default)]
struct CategoryAccumulator {
    net_cents: i64,
    gross_cents: i64,
    refunds_cents: i64,
    count: usize,
    merchants: BTreeSet<String>,
    monthly_net_cents: BTreeMap<String, i64>,
}

/// Mutable state collected in a single pass over all transactions.
#[derive(Default)]
struct StatsAccumulator {
    gross_purchases_cents: i64,
    refunds_total_cents: i64,
    purchase_count: usize,
    refund_count: usize,
    positive_amounts: Vec<i64>,
    earliest_date: Option<Date>,
    latest_date: Option<Date>,
    monthly_map: BTreeMap<StatementMonth, MonthAccumulator>,
    yearly_map: BTreeMap<i32, YearAccumulator>,
    weekday_totals: [(i64, usize); 7],
    merchant_map: HashMap<String, MerchantAccumulator>,
    merchant_by_year: HashMap<(String, i32), i64>,
    category_map: HashMap<String, CategoryAccumulator>,
    dj_net_cents: i64,
    dj_count: usize,
    non_dj_net_cents: i64,
    non_dj_count: usize,
}

impl StatsAccumulator {
    /// Record one transaction into every summary, period, merchant, and category bucket.
    fn record_item(&mut self, item: &VisaItem, rules: &ProcessingRules) {
        let cents = item.sum_cents;
        if cents >= 0 {
            self.gross_purchases_cents += cents;
            self.purchase_count += 1;
            self.positive_amounts.push(cents);
        } else {
            self.refunds_total_cents += cents;
            self.refund_count += 1;
        }

        self.earliest_date = Some(self.earliest_date.map_or(item.date, |current| current.min(item.date)));
        self.latest_date = Some(self.latest_date.map_or(item.date, |current| current.max(item.date)));

        let year = i32::from(item.date.year());
        let month = i32::from(item.date.month());
        let statement_month = StatementMonth { year, month };
        let month_label = statement_month.format_ym();

        let month_entry = self.monthly_map.entry(statement_month).or_default();
        if cents >= 0 {
            month_entry.gross_cents += cents;
        } else {
            month_entry.refunds_cents += cents;
        }
        month_entry.net_cents += cents;
        month_entry.count += 1;

        let year_entry = self.yearly_map.entry(year).or_default();
        if cents >= 0 {
            year_entry.gross_cents += cents;
        } else {
            year_entry.refunds_cents += cents;
        }
        year_entry.net_cents += cents;
        year_entry.count += 1;
        year_entry.months.insert(month);

        let weekday_index = weekday_to_index(item.date.weekday());
        if let Some(slot) = self.weekday_totals.get_mut(weekday_index) {
            slot.0 += cents;
            slot.1 += 1;
        }

        *self.merchant_by_year.entry((item.name.clone(), year)).or_insert(0) += cents;

        let merchant_entry = self
            .merchant_map
            .entry(item.name.clone())
            .or_insert_with(|| MerchantAccumulator {
                category: item.category.clone(),
                net_cents: 0,
                gross_cents: 0,
                refunds_cents: 0,
                count: 0,
                min_cents: cents,
                max_cents: cents,
                months: BTreeSet::new(),
                first_date: item.date,
                last_date: item.date,
                positive_charges: Vec::new(),
            });
        merchant_entry.net_cents += cents;
        if cents >= 0 {
            merchant_entry.gross_cents += cents;
            if cents > 0 {
                merchant_entry.positive_charges.push((item.date, cents));
            }
        } else {
            merchant_entry.refunds_cents += cents;
        }
        merchant_entry.count += 1;
        merchant_entry.min_cents = merchant_entry.min_cents.min(cents);
        merchant_entry.max_cents = merchant_entry.max_cents.max(cents);
        merchant_entry.months.insert(statement_month);
        merchant_entry.first_date = merchant_entry.first_date.min(item.date);
        merchant_entry.last_date = merchant_entry.last_date.max(item.date);

        let category_entry = self.category_map.entry(item.category.clone()).or_default();
        category_entry.net_cents += cents;
        if cents >= 0 {
            category_entry.gross_cents += cents;
        } else {
            category_entry.refunds_cents += cents;
        }
        category_entry.count += 1;
        category_entry.merchants.insert(item.name.clone());
        *category_entry.monthly_net_cents.entry(month_label).or_insert(0) += cents;

        if rules.is_dj_item(&item.name) {
            self.dj_net_cents += cents;
            self.dj_count += 1;
        } else {
            self.non_dj_net_cents += cents;
            self.non_dj_count += 1;
        }
    }
}

/// Compute comprehensive multi-year statistics for `items` and their source `statements`.
#[must_use]
pub fn compute_statistics(
    items: &[VisaItem],
    statements: &[StatementMetadata],
    rules: &ProcessingRules,
    extra_warnings: &[ReconciliationWarning],
) -> VisaStatistics {
    let mut accumulator = StatsAccumulator::default();
    for item in items {
        accumulator.record_item(item, rules);
    }

    let net_total_cents = accumulator.gross_purchases_cents + accumulator.refunds_total_cents;
    let total_count = items.len();
    let active_months = accumulator.monthly_map.len();
    let span_days = match (accumulator.earliest_date, accumulator.latest_date) {
        (Some(start), Some(end)) => inclusive_span_days(start, end),
        _ => 0,
    };

    accumulator.positive_amounts.sort_unstable();
    let summary = SpendingSummary {
        net_total_cents,
        gross_purchases_cents: accumulator.gross_purchases_cents,
        refunds_total_cents: accumulator.refunds_total_cents,
        total_count,
        purchase_count: accumulator.purchase_count,
        refund_count: accumulator.refund_count,
        unique_merchants: accumulator.merchant_map.len(),
        statement_count: statements.len(),
        active_months,
        earliest_date: accumulator
            .earliest_date
            .map(|date| date.strftime("%Y-%m-%d").to_string()),
        latest_date: accumulator
            .latest_date
            .map(|date| date.strftime("%Y-%m-%d").to_string()),
        span_days,
        average_per_item_cents: rounded_div(net_total_cents, total_count),
        average_purchase_cents: rounded_div(accumulator.gross_purchases_cents, accumulator.purchase_count),
        daily_average_cents: rounded_div(net_total_cents, span_days),
        weekly_average_cents: if span_days > 0 {
            ((net_total_cents as f64) / (span_days as f64 / 7.0)).round() as i64
        } else {
            0
        },
        monthly_average_cents: rounded_div(net_total_cents, active_months),
        min_purchase_cents: accumulator.positive_amounts.first().copied(),
        max_purchase_cents: accumulator.positive_amounts.last().copied(),
        median_purchase_cents: percentile_cents(&accumulator.positive_amounts, 50.0),
        p90_purchase_cents: percentile_cents(&accumulator.positive_amounts, 90.0),
        p95_purchase_cents: percentile_cents(&accumulator.positive_amounts, 95.0),
    };

    let monthly = build_monthly_stats(&accumulator.monthly_map);
    let yearly = build_yearly_stats(&accumulator.yearly_map);
    let (weekdays, weekday_split) = build_weekday_stats(&accumulator.weekday_totals, net_total_cents);
    let (merchants_by_spend, merchants_by_frequency) = build_merchant_stats(&accumulator.merchant_map, net_total_cents);
    let recurring = detect_recurring_merchants(&accumulator.merchant_map, active_months);
    let merchant_yoy_movers =
        build_merchant_yoy_movers(&yearly, &accumulator.merchant_map, &accumulator.merchant_by_year);
    let categories = build_category_stats(accumulator.category_map, net_total_cents);
    let dj_split = DjSplitStats {
        dj_net_cents: accumulator.dj_net_cents,
        dj_count: accumulator.dj_count,
        dj_share_percent: share_percent(accumulator.dj_net_cents, net_total_cents),
        non_dj_net_cents: accumulator.non_dj_net_cents,
        non_dj_count: accumulator.non_dj_count,
        non_dj_share_percent: share_percent(accumulator.non_dj_net_cents, net_total_cents),
    };

    VisaStatistics {
        summary,
        monthly,
        yearly,
        weekdays,
        weekday_split,
        merchants_by_spend,
        merchants_by_frequency,
        merchant_yoy_movers,
        categories,
        recurring,
        dj_split,
        largest_purchases: collect_largest_purchases(items),
        reconciliation: build_reconciliation_report(statements, extra_warnings),
    }
}

/// Collect up to `MAX_LARGEST_PURCHASES` positive purchases sorted descending by amount.
fn collect_largest_purchases(items: &[VisaItem]) -> Vec<LargestPurchase> {
    let mut largest: Vec<LargestPurchase> = items
        .iter()
        .filter(|item| item.sum_cents > 0)
        .map(|item| LargestPurchase {
            date: item.iso_date(),
            name: item.name.clone(),
            category: item.category.clone(),
            sum_cents: item.sum_cents,
        })
        .collect();
    largest.sort_by(|left, right| {
        right
            .sum_cents
            .cmp(&left.sum_cents)
            .then_with(|| left.date.cmp(&right.date))
            .then_with(|| left.name.cmp(&right.name))
    });
    largest.truncate(MAX_LARGEST_PURCHASES);
    largest
}

/// Map `jiff::civil::Weekday` to a zero-based Monday..Sunday array index.
const fn weekday_to_index(weekday: Weekday) -> usize {
    match weekday {
        Weekday::Monday => 0,
        Weekday::Tuesday => 1,
        Weekday::Wednesday => 2,
        Weekday::Thursday => 3,
        Weekday::Friday => 4,
        Weekday::Saturday => 5,
        Weekday::Sunday => 6,
    }
}

/// Compute inclusive calendar days between `start` and `end`.
fn inclusive_span_days(start: Date, end: Date) -> usize {
    let days = start.until(end).map_or(0, |span| i64::from(span.get_days()));
    (days.max(0) + 1) as usize
}

/// Divide `numerator` by `denominator` with half-away-from-zero rounding, returning `0` when `denominator == 0`.
fn rounded_div(numerator: i64, denominator: usize) -> i64 {
    if denominator == 0 {
        return 0;
    }
    ((numerator as f64) / (denominator as f64)).round() as i64
}

/// Compute `part` as a percentage of `total`, returning `0.0` when `total == 0`.
fn share_percent(part: i64, total: i64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (part as f64 / total as f64) * 100.0
    }
}

/// Compute percentage change from `previous` to `current`, returning `None` when `previous == 0`.
fn delta_percent(previous: i64, current: i64) -> Option<f64> {
    if previous == 0 {
        None
    } else {
        Some(((current - previous) as f64 / previous.abs() as f64) * 100.0)
    }
}

/// Compute a linear-interpolated percentile over a sorted non-empty slice of cent amounts.
fn percentile_cents(sorted: &[i64], percentile: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return sorted.first().copied();
    }
    let rank = (percentile / 100.0) * ((sorted.len() - 1) as f64);
    let lower_index = rank.floor() as usize;
    let upper_index = rank.ceil() as usize;
    let lower = *sorted.get(lower_index)?;
    let upper = *sorted.get(upper_index)?;
    let weight = rank - (lower_index as f64);
    let interpolated = weight.mul_add((upper - lower) as f64, lower as f64);
    Some(interpolated.round() as i64)
}

/// Build chronological monthly statistics with month-over-month deltas and trailing 3-month rolling averages.
fn build_monthly_stats(monthly_map: &BTreeMap<StatementMonth, MonthAccumulator>) -> Vec<MonthlyStats> {
    let mut result: Vec<MonthlyStats> = Vec::with_capacity(monthly_map.len());
    let mut recent_window: Vec<i64> = Vec::with_capacity(monthly_map.len());
    let mut previous_net: Option<i64> = None;

    for (&statement_month, acc) in monthly_map {
        let mom_delta_cents = previous_net.map(|prev| acc.net_cents - prev);
        let mom_delta_percent = previous_net.and_then(|prev| delta_percent(prev, acc.net_cents));

        recent_window.push(acc.net_cents);
        let window_start = recent_window.len().saturating_sub(3);
        let window_slice = recent_window.get(window_start..).unwrap_or(&recent_window);
        let window_sum: i64 = window_slice.iter().sum();
        let rolling_3m_avg_cents = rounded_div(window_sum, window_slice.len());

        result.push(MonthlyStats {
            year: statement_month.year,
            month: statement_month.month,
            label: statement_month.format_ym(),
            gross_cents: acc.gross_cents,
            refunds_cents: acc.refunds_cents,
            net_cents: acc.net_cents,
            count: acc.count,
            mom_delta_cents,
            mom_delta_percent,
            rolling_3m_avg_cents,
        });
        previous_net = Some(acc.net_cents);
    }
    result
}

/// Build chronological yearly statistics with year-over-year deltas.
fn build_yearly_stats(yearly_map: &BTreeMap<i32, YearAccumulator>) -> Vec<YearlyStats> {
    let mut result: Vec<YearlyStats> = Vec::with_capacity(yearly_map.len());
    let mut previous_net: Option<i64> = None;

    for (&year, acc) in yearly_map {
        let active_months = acc.months.len();
        let yoy_delta_cents = previous_net.map(|prev| acc.net_cents - prev);
        let yoy_delta_percent = previous_net.and_then(|prev| delta_percent(prev, acc.net_cents));

        result.push(YearlyStats {
            year,
            gross_cents: acc.gross_cents,
            refunds_cents: acc.refunds_cents,
            net_cents: acc.net_cents,
            count: acc.count,
            active_months,
            monthly_average_cents: rounded_div(acc.net_cents, active_months),
            yoy_delta_cents,
            yoy_delta_percent,
        });
        previous_net = Some(acc.net_cents);
    }
    result
}

/// Build weekday statistics array and weekday-versus-weekend split.
fn build_weekday_stats(weekday_totals: &[(i64, usize); 7], net_total_cents: i64) -> ([WeekdayStats; 7], WeekdaySplit) {
    let stats = std::array::from_fn(|index| {
        let (full_name, short_name) = WEEKDAY_NAMES.get(index).copied().unwrap_or(("Unknown", "Unk"));
        let (net_cents, count) = weekday_totals.get(index).copied().unwrap_or((0, 0));
        WeekdayStats {
            weekday_index: index as u8,
            name: full_name.to_owned(),
            short_name: short_name.to_owned(),
            net_cents,
            count,
            share_percent: share_percent(net_cents, net_total_cents),
        }
    });

    let weekday_cents: i64 = stats.iter().take(5).map(|day| day.net_cents).sum();
    let weekday_count: usize = stats.iter().take(5).map(|day| day.count).sum();
    let weekend_cents: i64 = stats.iter().skip(5).map(|day| day.net_cents).sum();
    let weekend_count: usize = stats.iter().skip(5).map(|day| day.count).sum();

    let split = WeekdaySplit {
        weekday_cents,
        weekday_count,
        weekday_share_percent: share_percent(weekday_cents, net_total_cents),
        weekend_cents,
        weekend_count,
        weekend_share_percent: share_percent(weekend_cents, net_total_cents),
    };
    (stats, split)
}

/// Build merchant statistics sorted by spend and by transaction frequency.
fn build_merchant_stats(
    merchant_map: &HashMap<String, MerchantAccumulator>,
    net_total_cents: i64,
) -> (Vec<MerchantStats>, Vec<MerchantStats>) {
    let mut by_spend: Vec<MerchantStats> = merchant_map
        .iter()
        .map(|(name, acc)| MerchantStats {
            name: name.clone(),
            category: acc.category.clone(),
            net_cents: acc.net_cents,
            gross_cents: acc.gross_cents,
            refunds_cents: acc.refunds_cents,
            share_percent: share_percent(acc.net_cents, net_total_cents),
            count: acc.count,
            average_cents: rounded_div(acc.net_cents, acc.count),
            min_cents: acc.min_cents,
            max_cents: acc.max_cents,
            active_months: acc.months.len(),
            first_seen: acc.first_date.strftime("%Y-%m-%d").to_string(),
            last_seen: acc.last_date.strftime("%Y-%m-%d").to_string(),
        })
        .collect();

    by_spend.sort_by(|left, right| {
        right
            .net_cents
            .cmp(&left.net_cents)
            .then_with(|| left.name.cmp(&right.name))
    });

    let mut by_frequency = by_spend.clone();
    by_frequency.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| right.net_cents.cmp(&left.net_cents))
            .then_with(|| left.name.cmp(&right.name))
    });

    (by_spend, by_frequency)
}

/// Detect likely recurring subscriptions and services across months.
fn detect_recurring_merchants(
    merchant_map: &HashMap<String, MerchantAccumulator>,
    total_active_months: usize,
) -> Vec<RecurringMerchant> {
    let mut recurring = Vec::new();

    for (name, acc) in merchant_map {
        if acc.months.len() < RECURRING_MIN_MONTHS || acc.positive_charges.len() < RECURRING_MIN_MONTHS {
            continue;
        }

        let mut amounts: Vec<i64> = acc.positive_charges.iter().map(|&(_, cents)| cents).collect();
        amounts.sort_unstable();
        let typical_amount_cents = percentile_cents(&amounts, 50.0).unwrap_or(0);
        if typical_amount_cents <= 0 {
            continue;
        }

        let mean = amounts.iter().sum::<i64>() as f64 / amounts.len() as f64;
        let variance = amounts
            .iter()
            .map(|&amount| {
                let diff = amount as f64 - mean;
                diff * diff
            })
            .sum::<f64>()
            / amounts.len() as f64;
        let coeff_of_variation = if mean > 0.0 { variance.sqrt() / mean } else { 1.0 };

        let mut dates: Vec<Date> = acc.positive_charges.iter().map(|&(date, _)| date).collect();
        dates.sort_unstable();
        let mut day_gaps: Vec<i64> = dates
            .windows(2)
            .filter_map(|pair| {
                let first = pair.first()?;
                let second = pair.get(1)?;
                first.until(*second).ok().map(|span| i64::from(span.get_days()))
            })
            .filter(|&days| days > 0)
            .collect();
        day_gaps.sort_unstable();
        let median_gap = percentile_cents(&day_gaps, 50.0).unwrap_or(0);
        let monthly_cadence = (20..=40).contains(&median_gap);
        let steady_amount = coeff_of_variation <= 0.25;
        let high_presence = total_active_months > 0
            && (acc.months.len() as f64 / total_active_months as f64) >= 0.6
            && coeff_of_variation <= 0.35;

        if !(steady_amount || (monthly_cadence && coeff_of_variation <= 0.45) || high_presence) {
            continue;
        }

        let total_cents: i64 = amounts.iter().sum();
        let distinct_months = acc.months.len();
        let estimated_monthly_cents = rounded_div(total_cents, distinct_months);
        recurring.push(RecurringMerchant {
            name: name.clone(),
            category: acc.category.clone(),
            distinct_months,
            occurrences: acc.positive_charges.len(),
            typical_amount_cents,
            total_cents,
            estimated_monthly_cents,
            estimated_annual_cents: estimated_monthly_cents * 12,
            first_seen: acc.first_date.strftime("%Y-%m-%d").to_string(),
            last_seen: acc.last_date.strftime("%Y-%m-%d").to_string(),
        });
    }

    recurring.sort_by(|left, right| {
        right
            .estimated_annual_cents
            .cmp(&left.estimated_annual_cents)
            .then_with(|| left.name.cmp(&right.name))
    });
    recurring
}

/// Compare merchant spend between the two most recent years when spanning multiple years.
fn build_merchant_yoy_movers(
    yearly: &[YearlyStats],
    merchant_map: &HashMap<String, MerchantAccumulator>,
    merchant_by_year: &HashMap<(String, i32), i64>,
) -> Vec<MerchantYoYChange> {
    if yearly.len() < 2 {
        return Vec::new();
    }
    let Some(current_year) = yearly.last().map(|entry| entry.year) else {
        return Vec::new();
    };
    let Some(previous_year) = yearly.get(yearly.len() - 2).map(|entry| entry.year) else {
        return Vec::new();
    };

    let mut movers: Vec<MerchantYoYChange> = merchant_map
        .iter()
        .filter_map(|(name, acc)| {
            let previous_cents = merchant_by_year
                .get(&(name.clone(), previous_year))
                .copied()
                .unwrap_or(0);
            let current_cents = merchant_by_year
                .get(&(name.clone(), current_year))
                .copied()
                .unwrap_or(0);
            let delta_cents = current_cents - previous_cents;
            if delta_cents == 0 {
                return None;
            }
            Some(MerchantYoYChange {
                name: name.clone(),
                category: acc.category.clone(),
                previous_year,
                current_year,
                previous_cents,
                current_cents,
                delta_cents,
                delta_percent: delta_percent(previous_cents, current_cents),
            })
        })
        .collect();

    movers.sort_by(|left, right| {
        right
            .delta_cents
            .abs()
            .cmp(&left.delta_cents.abs())
            .then_with(|| left.name.cmp(&right.name))
    });
    movers.truncate(MAX_YOY_MOVERS);
    movers
}

/// Convert accumulated category data into a descending-sorted vector.
fn build_category_stats(
    category_map: HashMap<String, CategoryAccumulator>,
    net_total_cents: i64,
) -> Vec<CategoryStats> {
    let mut categories: Vec<CategoryStats> = category_map
        .into_iter()
        .map(|(name, acc)| CategoryStats {
            name,
            net_cents: acc.net_cents,
            gross_cents: acc.gross_cents,
            refunds_cents: acc.refunds_cents,
            share_percent: share_percent(acc.net_cents, net_total_cents),
            count: acc.count,
            merchant_count: acc.merchants.len(),
            monthly_net_cents: acc.monthly_net_cents,
        })
        .collect();

    categories.sort_by(|left, right| {
        right
            .net_cents
            .cmp(&left.net_cents)
            .then_with(|| left.name.cmp(&right.name))
    });
    categories
}

/// Combine statement total reconciliation with any extra sync warnings (such as duplicate statements).
fn build_reconciliation_report(
    statements: &[StatementMetadata],
    extra_warnings: &[ReconciliationWarning],
) -> ReconciliationReport {
    let mut matched_statements = 0;
    let mut mismatched_statements = 0;
    for statement in statements {
        if let Some(declared) = statement.declared_total_cents {
            if declared == statement.parsed_total_cents {
                matched_statements += 1;
            } else {
                mismatched_statements += 1;
            }
        }
    }

    let mut warnings = check_reconciliation(statements);
    for warning in extra_warnings {
        if !warnings.contains(warning) {
            warnings.push(warning.clone());
        }
    }

    ReconciliationReport {
        statement_count: statements.len(),
        matched_statements,
        mismatched_statements,
        warnings,
    }
}

#[cfg(test)]
mod test_compute_statistics {
    use super::*;

    fn item(year: i16, month: i8, day: i8, name: &str, cents: i64, category: &str) -> VisaItem {
        VisaItem::new(
            Date::new(year, month, day).unwrap(),
            name.to_string(),
            name.to_string(),
            cents,
            category.to_string(),
        )
    }

    #[test]
    fn handles_empty_and_single_item_inputs() {
        let rules = ProcessingRules::default();
        let empty = compute_statistics(&[], &[], &rules, &[]);
        assert_eq!(empty.summary.net_total_cents, 0);
        assert_eq!(empty.summary.total_count, 0);
        assert!(empty.summary.median_purchase_cents.is_none());
        assert_eq!(empty.monthly, [] as [MonthlyStats; 0]);

        let single = compute_statistics(
            &[item(2024, 5, 10, "SPOTIFY", 999, "Subscriptions & Digital")],
            &[],
            &rules,
            &[],
        );
        assert_eq!(single.summary.net_total_cents, 999);
        assert_eq!(single.summary.gross_purchases_cents, 999);
        assert_eq!(single.summary.refunds_total_cents, 0);
        assert_eq!(single.summary.span_days, 1);
        assert_eq!(single.summary.median_purchase_cents, Some(999));
        assert_eq!(single.summary.p90_purchase_cents, Some(999));
        assert_eq!(single.monthly.len(), 1);
        assert_eq!(single.yearly.len(), 1);
    }

    #[test]
    fn separates_purchases_refunds_percentiles_and_dj_split() {
        let rules = ProcessingRules::default();
        let items = vec![
            item(2024, 1, 1, "K-MARKET", 1_000, "Groceries"),
            item(2024, 1, 2, "K-MARKET", 2_000, "Groceries"),
            item(2024, 1, 3, "PAYPAL BANDCAMP", 3_000, "Music & DJ"),
            item(2024, 1, 4, "VERKKOKAUPPA.COM", 10_000, "Electronics & Shopping"),
            item(2024, 1, 5, "VERKKOKAUPPA.COM", -2_500, "Electronics & Shopping"),
        ];
        let stats = compute_statistics(&items, &[], &rules, &[]);

        assert_eq!(stats.summary.gross_purchases_cents, 16_000);
        assert_eq!(stats.summary.refunds_total_cents, -2_500);
        assert_eq!(stats.summary.net_total_cents, 13_500);
        assert_eq!(stats.summary.purchase_count, 4);
        assert_eq!(stats.summary.refund_count, 1);
        assert_eq!(stats.summary.min_purchase_cents, Some(1_000));
        assert_eq!(stats.summary.max_purchase_cents, Some(10_000));
        assert_eq!(stats.summary.median_purchase_cents, Some(2_500));
        assert_eq!(stats.dj_split.dj_count, 3);
        assert_eq!(stats.dj_split.non_dj_count, 2);
        assert_eq!(stats.largest_purchases[0].name, "VERKKOKAUPPA.COM");
        assert_eq!(stats.largest_purchases[0].sum_cents, 10_000);
    }

    #[test]
    fn computes_multi_year_yoy_rolling_average_and_recurring_subscriptions() {
        let rules = ProcessingRules::default();
        let items = vec![
            item(2024, 1, 15, "SPOTIFY", 1_099, "Subscriptions & Digital"),
            item(2024, 2, 15, "SPOTIFY", 1_099, "Subscriptions & Digital"),
            item(2024, 3, 15, "SPOTIFY", 1_099, "Subscriptions & Digital"),
            item(2024, 4, 15, "SPOTIFY", 1_099, "Subscriptions & Digital"),
            item(2024, 2, 10, "WOLT", 2_000, "Dining & Delivery"),
            item(2025, 1, 15, "SPOTIFY", 1_199, "Subscriptions & Digital"),
            item(2025, 2, 15, "WOLT", 8_000, "Dining & Delivery"),
        ];
        let stats = compute_statistics(&items, &[], &rules, &[]);

        assert_eq!(stats.yearly.len(), 2);
        assert_eq!(stats.yearly[0].year, 2024);
        assert_eq!(stats.yearly[0].net_cents, 6_396);
        assert_eq!(stats.yearly[1].year, 2025);
        assert_eq!(stats.yearly[1].net_cents, 9_199);
        assert_eq!(stats.yearly[1].yoy_delta_cents, Some(2_803));

        // 3-month rolling average for 2024-03 covers Jan (1099), Feb (3099), Mar (1099) -> avg 1766.
        assert_eq!(stats.monthly[2].label, "2024-03");
        assert_eq!(stats.monthly[2].rolling_3m_avg_cents, 1_766);

        // Spotify appears in 5 distinct months with near-constant amount -> detected as recurring.
        assert_eq!(stats.recurring.len(), 1);
        assert_eq!(stats.recurring[0].name, "SPOTIFY");
        assert_eq!(stats.recurring[0].distinct_months, 5);
        assert_eq!(stats.recurring[0].typical_amount_cents, 1_099);

        // Biggest YoY mover is WOLT (+6000 cents).
        assert_eq!(stats.merchant_yoy_movers[0].name, "WOLT");
        assert_eq!(stats.merchant_yoy_movers[0].delta_cents, 6_000);
    }

    #[test]
    fn tracks_weekday_versus_weekend_split() {
        let rules = ProcessingRules::default();
        // 2024-06-03 is Monday, 2024-06-08 is Saturday.
        let items = vec![
            item(2024, 6, 3, "K-MARKET", 4_000, "Groceries"),
            item(2024, 6, 8, "WOLT", 6_000, "Dining & Delivery"),
        ];
        let stats = compute_statistics(&items, &[], &rules, &[]);
        assert_eq!(stats.weekdays[0].name, "Monday");
        assert_eq!(stats.weekdays[0].net_cents, 4_000);
        assert_eq!(stats.weekdays[5].name, "Saturday");
        assert_eq!(stats.weekdays[5].net_cents, 6_000);
        assert_eq!(stats.weekday_split.weekday_cents, 4_000);
        assert_eq!(stats.weekday_split.weekend_cents, 6_000);
    }
}

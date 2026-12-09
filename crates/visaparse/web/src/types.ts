/**
 * Shared TypeScript types for the visaparse offline HTML report.
 *
 * Mirrors the JSON payload serialized by crates/visaparse/src/html_report.rs
 * and defines client-side filter state and derived chart metric structures.
 */

export interface ReportItem {
  date: string;
  year: number;
  month: number;
  weekday: number;
  name: string;
  raw_name: string;
  category: string;
  sum_cents: number;
  is_dj: boolean;
}

export interface StatementMonthRecord {
  year: number;
  month: number;
}

export type ReconciliationWarning =
  | {
      kind: "total_mismatch";
      source_path: string;
      invoice_number: string | null;
      declared_cents: number;
      parsed_cents: number;
      difference_cents: number;
    }
  | {
      kind: "duplicate_statement";
      source_path: string;
      existing_path: string;
      content_hash: string;
    }
  | {
      kind: "missing_months";
      from: StatementMonthRecord;
      to: StatementMonthRecord;
      missing: StatementMonthRecord[];
    };

export interface ReconciliationReport {
  statement_count: number;
  matched_statements: number;
  mismatched_statements: number;
  warnings: ReconciliationWarning[];
}

export interface RecurringMerchant {
  name: string;
  category: string;
  distinct_months: number;
  occurrences: number;
  typical_amount_cents: number;
  total_cents: number;
  estimated_monthly_cents: number;
  estimated_annual_cents: number;
  first_seen: string;
  last_seen: string;
}

export interface MerchantYoYChange {
  name: string;
  category: string;
  previous_year: number;
  current_year: number;
  previous_cents: number;
  current_cents: number;
  delta_cents: number;
  delta_percent: number | null;
}

export interface ReportPayload {
  title?: string;
  generated_at?: string;
  items?: ReportItem[];
  reconciliation?: ReconciliationReport;
  recurring?: RecurringMerchant[];
  yoy_movers?: MerchantYoYChange[];
}

export type SortField = "date" | "name" | "category" | "sum_cents";
export type SortDirection = "asc" | "desc";
export type MonthlyChartMode = "timeline" | "yoy";
export type MerchantChartMode = "spend" | "freq";
export type InsightMode = "largest" | "movers";

export interface ReportFilterState {
  selectedYears: Set<number>;
  category: string;
  search: string;
  djOnly: boolean;
}

export interface ReportState extends ReportFilterState {
  monthlyMode: MonthlyChartMode;
  merchantMode: MerchantChartMode;
  insightMode: InsightMode;
  sortField: SortField;
  sortDir: SortDirection;
  page: number;
  showAllRows: boolean;
}

export interface MonthlyBucket {
  label: string;
  year: number;
  month: number;
  gross: number;
  refunds: number;
  net: number;
  count: number;
  rolling3m: number;
}

export interface YearlyBucket {
  year: number;
  gross: number;
  refunds: number;
  net: number;
  count: number;
  activeMonths: number;
  monthlyAvg: number;
}

export interface CategoryBucket {
  name: string;
  net: number;
  count: number;
  merchantCount: number;
  share: number;
}

export interface MerchantBucket {
  name: string;
  category: string;
  net: number;
  count: number;
  avg: number;
  share: number;
}

export interface WeekdayBucket {
  idx: number;
  name: string;
  net: number;
  count: number;
}

export interface ComputedMetrics {
  net: number;
  gross: number;
  refunds: number;
  purchaseCount: number;
  refundCount: number;
  totalCount: number;
  uniqueMerchants: number;
  activeMonths: number;
  monthlyAvg: number;
  median: number | null;
  p90: number | null;
  djNet: number;
  djCount: number;
  djShare: number;
  earliest: string | null;
  latest: string | null;
  monthly: MonthlyBucket[];
  yearly: YearlyBucket[];
  categories: CategoryBucket[];
  merchantsBySpend: MerchantBucket[];
  merchantsByFreq: MerchantBucket[];
  weekdays: WeekdayBucket[];
  largest: ReportItem[];
}

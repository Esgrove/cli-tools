/**
 * Pure formatting, filtering, aggregation, and CSV serialization helpers.
 *
 * Kept DOM-free so Bun unit tests exercise every calculation directly.
 */

import type {
  CategoryBucket,
  ComputedMetrics,
  MerchantBucket,
  MonthlyBucket,
  ReportFilterState,
  ReportItem,
  SortDirection,
  SortField,
  WeekdayBucket,
  YearlyBucket,
} from "./types";

export const WEEKDAY_NAMES = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] as const;

export const MONTH_SHORT_NAMES = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
] as const;

export interface FormattedDelta {
  text: string;
  className: string;
}

/** Formats signed integer cents with space-grouped thousands, decimal comma, and euro sign. */
export function formatEuro(cents: number): string {
  const negative = cents < 0;
  const absoluteCents = Math.abs(Math.round(cents));
  const euros = Math.floor(absoluteCents / 100);
  const remainder = absoluteCents % 100;
  const whole = String(euros).replace(/\B(?=(\d{3})+(?!\d))/g, " ");
  const fraction = remainder < 10 ? `0${remainder}` : String(remainder);
  return `${negative ? "-" : ""}${whole},${fraction}€`;
}

/** Formats signed integer cents concisely for chart axes (for example `1.5k€` or `240€`). */
export function formatCompactEuro(cents: number): string {
  const absoluteEuros = Math.abs(cents) / 100;
  const sign = cents < 0 ? "-" : "";
  if (absoluteEuros >= 1000) {
    return `${sign}${(absoluteEuros / 1000).toFixed(1)}k€`;
  }
  return `${sign}${Math.round(absoluteEuros)}€`;
}

/** Computes a formatted percentage delta and semantic tone class between two cent totals. */
export function formatDelta(previousCents: number, currentCents: number): FormattedDelta {
  if (previousCents === 0) {
    return { text: "—", className: "tone-muted" };
  }
  const percent = ((currentCents - previousCents) / Math.abs(previousCents)) * 100;
  const text = `${percent >= 0 ? "+" : ""}${percent.toFixed(1)}%`;
  const className =
    percent < -1
      ? "tone-positive"
      : percent > 15
        ? "tone-danger"
        : percent > 1
          ? "tone-warning"
          : "tone-muted";
  return { text, className };
}

/** Computes a linear-interpolated percentile from an ascending sorted array of numbers. */
export function percentile(sorted: readonly number[], targetPercentile: number): number | null {
  if (sorted.length === 0) {
    return null;
  }
  const first = sorted[0];
  if (sorted.length === 1 || first === undefined) {
    return first ?? null;
  }
  const rank = (targetPercentile / 100) * (sorted.length - 1);
  const lowerIndex = Math.floor(rank);
  const upperIndex = Math.ceil(rank);
  const lowerValue = sorted[lowerIndex] ?? first;
  const upperValue = sorted[upperIndex] ?? lowerValue;
  return Math.round(lowerValue + (rank - lowerIndex) * (upperValue - lowerValue));
}

/** Filters transactions by selected years, category, DJ toggle, and merchant substring query. */
export function filterItems(
  allItems: readonly ReportItem[],
  filter: ReportFilterState,
): ReportItem[] {
  const query = filter.search.trim().toUpperCase();
  return allItems.filter((item) => {
    if (filter.selectedYears.size > 0 && !filter.selectedYears.has(item.year)) {
      return false;
    }
    if (filter.category && item.category !== filter.category) {
      return false;
    }
    if (filter.djOnly && !item.is_dj) {
      return false;
    }
    if (query) {
      const inName = item.name.toUpperCase().includes(query);
      const inRaw = item.raw_name.toUpperCase().includes(query);
      if (!inName && !inRaw) {
        return false;
      }
    }
    return true;
  });
}

/** Sorts a copy of items by the chosen column and direction. */
export function sortItems(
  items: readonly ReportItem[],
  sortField: SortField,
  sortDirection: SortDirection,
): ReportItem[] {
  return items.toSorted((left, right) => {
    let comparison = 0;
    if (sortField === "sum_cents") {
      comparison = left.sum_cents - right.sum_cents;
    } else if (sortField === "name") {
      comparison = left.name.localeCompare(right.name);
    } else if (sortField === "category") {
      comparison = left.category.localeCompare(right.category);
    } else {
      comparison = left.date.localeCompare(right.date);
    }
    return sortDirection === "asc" ? comparison : -comparison;
  });
}

/** Aggregates KPI totals, monthly/yearly series, categories, merchants, weekdays, and largest purchases. */
export function computeMetrics(items: readonly ReportItem[]): ComputedMetrics {
  let gross = 0;
  let refunds = 0;
  let purchaseCount = 0;
  let refundCount = 0;
  const positiveAmounts: number[] = [];
  let djNet = 0;
  let djCount = 0;
  let earliest: string | null = null;
  let latest: string | null = null;

  const monthlyMap = new Map<string, MonthlyBucket>();
  const yearlyMap = new Map<
    number,
    {
      year: number;
      gross: number;
      refunds: number;
      net: number;
      count: number;
      months: Set<number>;
    }
  >();
  const categoryMap = new Map<
    string,
    { name: string; net: number; count: number; merchants: Set<string> }
  >();
  const merchantMap = new Map<
    string,
    { name: string; category: string; net: number; count: number }
  >();
  const weekdays: WeekdayBucket[] = WEEKDAY_NAMES.map((name, idx) => ({
    idx,
    name,
    net: 0,
    count: 0,
  }));

  for (const item of items) {
    const cents = item.sum_cents;
    if (cents >= 0) {
      gross += cents;
      purchaseCount += 1;
      positiveAmounts.push(cents);
    } else {
      refunds += cents;
      refundCount += 1;
    }

    if (item.is_dj) {
      djNet += cents;
      djCount += 1;
    }

    if (earliest === null || item.date < earliest) {
      earliest = item.date;
    }
    if (latest === null || item.date > latest) {
      latest = item.date;
    }

    const monthKey = `${item.year}-${item.month < 10 ? `0${item.month}` : String(item.month)}`;
    let monthEntry = monthlyMap.get(monthKey);
    if (!monthEntry) {
      monthEntry = {
        label: monthKey,
        year: item.year,
        month: item.month,
        gross: 0,
        refunds: 0,
        net: 0,
        count: 0,
        rolling3m: 0,
      };
      monthlyMap.set(monthKey, monthEntry);
    }
    monthEntry.net += cents;
    monthEntry.count += 1;
    if (cents >= 0) {
      monthEntry.gross += cents;
    } else {
      monthEntry.refunds += cents;
    }

    let yearEntry = yearlyMap.get(item.year);
    if (!yearEntry) {
      yearEntry = {
        year: item.year,
        gross: 0,
        refunds: 0,
        net: 0,
        count: 0,
        months: new Set<number>(),
      };
      yearlyMap.set(item.year, yearEntry);
    }
    yearEntry.net += cents;
    yearEntry.count += 1;
    yearEntry.months.add(item.month);
    if (cents >= 0) {
      yearEntry.gross += cents;
    } else {
      yearEntry.refunds += cents;
    }

    let categoryEntry = categoryMap.get(item.category);
    if (!categoryEntry) {
      categoryEntry = {
        name: item.category,
        net: 0,
        count: 0,
        merchants: new Set<string>(),
      };
      categoryMap.set(item.category, categoryEntry);
    }
    categoryEntry.net += cents;
    categoryEntry.count += 1;
    categoryEntry.merchants.add(item.name);

    let merchantEntry = merchantMap.get(item.name);
    if (!merchantEntry) {
      merchantEntry = { name: item.name, category: item.category, net: 0, count: 0 };
      merchantMap.set(item.name, merchantEntry);
    }
    merchantEntry.net += cents;
    merchantEntry.count += 1;

    const weekdayBucket = weekdays[item.weekday];
    if (weekdayBucket) {
      weekdayBucket.net += cents;
      weekdayBucket.count += 1;
    }
  }

  const sortedPositiveAmounts = positiveAmounts.toSorted((a, b) => a - b);
  const net = gross + refunds;

  const monthly = [...monthlyMap.values()].toSorted((a, b) => a.label.localeCompare(b.label));
  for (let i = 0; i < monthly.length; i += 1) {
    const start = Math.max(0, i - 2);
    let sum = 0;
    for (let j = start; j <= i; j += 1) {
      sum += monthly[j]?.net ?? 0;
    }
    const target = monthly[i];
    if (target) {
      target.rolling3m = Math.round(sum / (i - start + 1));
    }
  }

  const yearly: YearlyBucket[] = [...yearlyMap.values()]
    .toSorted((a, b) => a.year - b.year)
    .map((entry) => {
      const activeMonths = entry.months.size;
      return {
        year: entry.year,
        gross: entry.gross,
        refunds: entry.refunds,
        net: entry.net,
        count: entry.count,
        activeMonths,
        monthlyAvg: activeMonths > 0 ? Math.round(entry.net / activeMonths) : 0,
      };
    });

  const categories: CategoryBucket[] = [...categoryMap.values()]
    .map((entry) => ({
      name: entry.name,
      net: entry.net,
      count: entry.count,
      merchantCount: entry.merchants.size,
      share: net !== 0 ? (entry.net / net) * 100 : 0,
    }))
    .toSorted((a, b) => b.net - a.net || a.name.localeCompare(b.name));

  const merchantsBySpend: MerchantBucket[] = [...merchantMap.values()]
    .map((entry) => ({
      name: entry.name,
      category: entry.category,
      net: entry.net,
      count: entry.count,
      avg: entry.count > 0 ? Math.round(entry.net / entry.count) : 0,
      share: net !== 0 ? (entry.net / net) * 100 : 0,
    }))
    .toSorted((a, b) => b.net - a.net || a.name.localeCompare(b.name));

  const merchantsByFreq = merchantsBySpend.toSorted(
    (a, b) => b.count - a.count || b.net - a.net || a.name.localeCompare(b.name),
  );

  const largest = items
    .filter((item) => item.sum_cents > 0)
    .toSorted((a, b) => b.sum_cents - a.sum_cents || a.date.localeCompare(b.date))
    .slice(0, 15);

  return {
    net,
    gross,
    refunds,
    purchaseCount,
    refundCount,
    totalCount: items.length,
    uniqueMerchants: merchantsBySpend.length,
    activeMonths: monthly.length,
    monthlyAvg: monthly.length > 0 ? Math.round(net / monthly.length) : 0,
    median: percentile(sortedPositiveAmounts, 50),
    p90: percentile(sortedPositiveAmounts, 90),
    djNet,
    djCount,
    djShare: net !== 0 ? (djNet / net) * 100 : 0,
    earliest,
    latest,
    monthly,
    yearly,
    categories,
    merchantsBySpend,
    merchantsByFreq,
    weekdays,
    largest,
  };
}

/** Quotes an RFC 4180 CSV field when it contains commas, quotes, or line breaks. */
function escapeCsvField(value: string): string {
  return /[",\n\r]/.test(value) ? `"${value.replaceAll('"', '""')}"` : value;
}

/** Formats filtered transactions as RFC 4180 CSV with Date, Name, Category, and Sum columns. */
export function buildFilteredCsv(items: readonly ReportItem[]): string {
  const lines = ["Date,Name,Category,Sum"];
  for (const item of items) {
    const euros = (item.sum_cents / 100).toFixed(2);
    lines.push(
      [item.date, escapeCsvField(item.name), escapeCsvField(item.category), euros].join(","),
    );
  }
  return `${lines.join("\n")}\n`;
}

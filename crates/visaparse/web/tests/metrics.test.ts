/**
 * Unit tests for visaparse HTML report formatting, filtering, and metrics helpers.
 */

import { describe, expect, test } from "bun:test";
import {
  buildFilteredCsv,
  computeMetrics,
  filterItems,
  formatCompactEuro,
  formatDelta,
  formatEuro,
  percentile,
  sortItems,
} from "../src/metrics";
import type { ReportItem } from "../src/types";

const SAMPLE_ITEMS: ReportItem[] = [
  {
    date: "2024-01-15",
    year: 2024,
    month: 1,
    weekday: 0,
    name: "K-MARKET",
    raw_name: "Osto K-MARKET KAMPPI",
    category: "Groceries",
    sum_cents: 2550,
    is_dj: false,
  },
  {
    date: "2024-02-10",
    year: 2024,
    month: 2,
    weekday: 5,
    name: "PAYPAL BANDCAMP",
    raw_name: "Osto PAYPAL *BANDCAMP",
    category: "Music & DJ",
    sum_cents: 1500,
    is_dj: true,
  },
  {
    date: "2024-03-05",
    year: 2024,
    month: 3,
    weekday: 1,
    name: "VERKKOKAUPPA.COM",
    raw_name: "Osto TC*VERKKOKAUPPA.COM",
    category: "Electronics & Shopping",
    sum_cents: 10000,
    is_dj: true,
  },
  {
    date: "2025-01-20",
    year: 2025,
    month: 1,
    weekday: 0,
    name: "VERKKOKAUPPA.COM",
    raw_name: "Hyvitys VERKKOKAUPPA.COM",
    category: "Electronics & Shopping",
    sum_cents: -2000,
    is_dj: true,
  },
];

describe("currency and delta formatting", () => {
  test("formats grouped euro values accurately including negative cents", () => {
    expect(formatEuro(123456)).toBe("1 234,56€");
    expect(formatEuro(-5)).toBe("-0,05€");
    expect(formatEuro(0)).toBe("0,00€");
    expect(formatCompactEuro(150000)).toBe("1.5k€");
    expect(formatCompactEuro(24500)).toBe("245€");
  });

  test("assigns semantic tone classes for deltas", () => {
    expect(formatDelta(0, 1000)).toEqual({ text: "—", className: "tone-muted" });
    expect(formatDelta(1000, 800)).toEqual({ text: "-20.0%", className: "tone-positive" });
    expect(formatDelta(1000, 1050)).toEqual({ text: "+5.0%", className: "tone-warning" });
    expect(formatDelta(1000, 1250)).toEqual({ text: "+25.0%", className: "tone-danger" });
  });

  test("computes linear interpolated percentiles", () => {
    expect(percentile([], 50)).toBeNull();
    expect(percentile([500], 90)).toBe(500);
    expect(percentile([1000, 2000, 3000, 10000], 50)).toBe(2500);
  });
});

describe("filtering, sorting, metrics, and CSV export", () => {
  test("filters by year, category, DJ toggle, and raw merchant query", () => {
    const only2024 = filterItems(SAMPLE_ITEMS, {
      selectedYears: new Set([2024]),
      category: "",
      search: "",
      djOnly: false,
    });
    expect(only2024).toHaveLength(3);

    const rawMatch = filterItems(SAMPLE_ITEMS, {
      selectedYears: new Set(),
      category: "Groceries",
      search: "kamppi",
      djOnly: false,
    });
    expect(rawMatch.map((item) => item.name)).toEqual(["K-MARKET"]);

    const djOnly = filterItems(SAMPLE_ITEMS, {
      selectedYears: new Set(),
      category: "",
      search: "",
      djOnly: true,
    });
    expect(djOnly).toHaveLength(3);
  });

  test("computes multi-year totals, rolling average, and sorting", () => {
    const metrics = computeMetrics(SAMPLE_ITEMS);
    expect(metrics.gross).toBe(14050);
    expect(metrics.refunds).toBe(-2000);
    expect(metrics.net).toBe(12050);
    expect(metrics.yearly).toHaveLength(2);
    expect(metrics.monthly).toHaveLength(4);
    expect(metrics.monthly[2]?.rolling3m).toBe(4683);
    expect(metrics.largest[0]?.sum_cents).toBe(10000);

    const sortedAsc = sortItems(SAMPLE_ITEMS, "sum_cents", "asc");
    expect(sortedAsc[0]?.sum_cents).toBe(-2000);
    expect(sortedAsc.at(-1)?.sum_cents).toBe(10000);
  });

  test("escapes quotes and commas in exported CSV", () => {
    const csv = buildFilteredCsv([
      {
        date: "2024-06-01",
        year: 2024,
        month: 6,
        weekday: 5,
        name: 'CAFE, "HELSINKI"',
        raw_name: "CAFE",
        category: "Dining & Delivery",
        sum_cents: 1250,
        is_dj: false,
      },
    ]);
    expect(csv).toBe(
      'Date,Name,Category,Sum\n2024-06-01,"CAFE, ""HELSINKI""",Dining & Delivery,12.50\n',
    );
  });
});

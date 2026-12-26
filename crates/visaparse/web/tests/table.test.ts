/**
 * Unit tests for visaparse HTML report transaction table filtering, sorting, and CSV export.
 */

import { describe, expect, test } from "bun:test";
import { type TransactionRowData, buildCsvFromRows, compareTransactionRows, matchesTableFilter } from "../src/table";

const SAMPLE_ROWS: TransactionRowData[] = [
  {
    year: 2024,
    date: "2024-01-15",
    name: "K-MARKET",
    rawName: "Osto K-MARKET KAMPPI",
    category: "Groceries",
    cents: 2550,
    isDj: false,
  },
  {
    year: 2024,
    date: "2024-02-10",
    name: "PAYPAL BANDCAMP",
    rawName: "Osto PAYPAL *BANDCAMP",
    category: "Music & DJ",
    cents: 1500,
    isDj: true,
  },
  {
    year: 2025,
    date: "2025-01-20",
    name: 'CAFE, "HELSINKI"',
    rawName: 'Osto CAFE, "HELSINKI"',
    category: "Dining & Delivery",
    cents: -500,
    isDj: true,
  },
];

describe("transaction table helpers", () => {
  test("filters rows by year, category, DJ flag, and merchant or raw text", () => {
    const filter2024 = {
      selectedYears: new Set([2024]),
      category: "",
      search: "",
      djOnly: false,
    };
    expect(SAMPLE_ROWS.filter((row) => matchesTableFilter(row, filter2024))).toHaveLength(2);

    const rawMatch = {
      selectedYears: new Set<number>(),
      category: "Groceries",
      search: "kamppi",
      djOnly: false,
    };
    expect(SAMPLE_ROWS.filter((row) => matchesTableFilter(row, rawMatch)).map((row) => row.name)).toEqual(["K-MARKET"]);

    const djOnly = {
      selectedYears: new Set<number>(),
      category: "",
      search: "",
      djOnly: true,
    };
    expect(SAMPLE_ROWS.filter((row) => matchesTableFilter(row, djOnly))).toHaveLength(2);
  });

  test("sorts rows by date, merchant, category, and signed cent amount", () => {
    const byCentsAsc = SAMPLE_ROWS.toSorted((left, right) => compareTransactionRows(left, right, "cents", "asc"));
    expect(byCentsAsc.map((row) => row.cents)).toEqual([-500, 1500, 2550]);

    const byDateDesc = SAMPLE_ROWS.toSorted((left, right) => compareTransactionRows(left, right, "date", "desc"));
    expect(byDateDesc[0]?.date).toBe("2025-01-20");
  });

  test("exports RFC 4180 escaped CSV rows", () => {
    const csv = buildCsvFromRows([SAMPLE_ROWS[2]!]);
    expect(csv).toBe('Date,Name,Category,Sum\n2025-01-20,"CAFE, ""HELSINKI""",Dining & Delivery,-5.00\n');
  });

  test("keeps text that a spreadsheet would run as a formula as text", () => {
    const rows = ["=1+1", "+358 SHOP", "-DISCOUNT", "@HOME, ESPOO", "\tTAB", "A=B"].map((name) => ({
      ...SAMPLE_ROWS[2]!,
      name,
      category: name,
    }));
    expect(buildCsvFromRows(rows).trimEnd().split("\n").slice(1)).toEqual([
      "2025-01-20,'=1+1,'=1+1,-5.00",
      "2025-01-20,'+358 SHOP,'+358 SHOP,-5.00",
      "2025-01-20,'-DISCOUNT,'-DISCOUNT,-5.00",
      `2025-01-20,"'@HOME, ESPOO","'@HOME, ESPOO",-5.00`,
      "2025-01-20,'\tTAB,'\tTAB,-5.00",
      "2025-01-20,A=B,A=B,-5.00",
    ]);
  });
});

/**
 * Pure filtering, sorting, and CSV serialization helpers for Rust-rendered transaction rows.
 */

export type SortField = "date" | "name" | "category" | "cents";
export type SortDirection = "asc" | "desc";

export interface TransactionRowData {
  year: number;
  date: string;
  name: string;
  rawName: string;
  category: string;
  cents: number;
  isDj: boolean;
}

export interface TableFilter {
  selectedYears: Set<number>;
  category: string;
  search: string;
  djOnly: boolean;
}

/** Returns true when a transaction row satisfies all active filter criteria. */
export function matchesTableFilter(row: TransactionRowData, filter: TableFilter): boolean {
  if (filter.selectedYears.size > 0 && !filter.selectedYears.has(row.year)) {
    return false;
  }
  if (filter.category && row.category !== filter.category) {
    return false;
  }
  if (filter.djOnly && !row.isDj) {
    return false;
  }
  const query = filter.search.trim().toUpperCase();
  if (query) {
    const matchesName = row.name.toUpperCase().includes(query);
    const matchesRaw = row.rawName.toUpperCase().includes(query);
    if (!matchesName && !matchesRaw) {
      return false;
    }
  }
  return true;
}

/** Compares two transaction rows according to the active sort field and direction. */
export function compareTransactionRows(
  left: TransactionRowData,
  right: TransactionRowData,
  field: SortField,
  direction: SortDirection,
): number {
  let comparison: number;
  if (field === "cents") {
    comparison = left.cents - right.cents;
  } else if (field === "name") {
    comparison = left.name.localeCompare(right.name);
  } else if (field === "category") {
    comparison = left.category.localeCompare(right.category);
  } else {
    comparison = left.date.localeCompare(right.date);
  }
  return direction === "asc" ? comparison : -comparison;
}

/**
 * Quotes an RFC 4180 CSV text field when it contains commas, quotes, or line breaks.
 * Text that a spreadsheet would run as a formula gets a leading apostrophe, which keeps the cell as text.
 */
function escapeCsvField(value: string): string {
  const text = /^[=+\-@\t\r]/.test(value) ? `'${value}` : value;
  return /[",\n\r]/.test(text) ? `"${text.replaceAll('"', '""')}"` : text;
}

/** Formats matching transaction rows as an RFC 4180 CSV document. */
export function buildCsvFromRows(rows: readonly TransactionRowData[]): string {
  const lines = ["Date,Name,Category,Sum"];
  for (const row of rows) {
    const euros = (row.cents / 100).toFixed(2);
    lines.push([row.date, escapeCsvField(row.name), escapeCsvField(row.category), euros].join(","));
  }
  return `${lines.join("\n")}\n`;
}

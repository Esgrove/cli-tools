/**
 * Lightweight browser interaction island for the Askama-rendered visaparse HTML report.
 *
 * All statistics, KPIs, SVG charts, and tables are rendered in Rust.
 * This script binds theme persistence, SVG hover readouts and tooltips,
 * panel view toggles, and client-side filtering/sorting/pagination on transaction rows.
 */

import {
  type SortDirection,
  type SortField,
  type TableFilter,
  type TransactionRowData,
  buildCsvFromRows,
  compareTransactionRows,
  matchesTableFilter,
} from "./table";

const THEME_STORAGE_KEY = "visaparse-theme";
const PAGE_SIZE = 100;

interface BoundTransactionRow {
  element: HTMLTableRowElement;
  data: TransactionRowData;
}

/** Updates theme toggle button text and aria-label to reflect the active theme. */
function syncThemeButtonLabel(): void {
  const button = document.getElementById("btn-theme");
  if (!button) {
    return;
  }
  const isDark = document.documentElement.classList.contains("dark");
  button.textContent = isDark ? "Light Theme" : "Dark Theme";
  button.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
}

/** Positions the floating tooltip near the pointer without clipping viewport bounds. */
function positionTooltip(tooltip: HTMLElement, event: MouseEvent): void {
  const padding = 12;
  let left = event.clientX + padding;
  let top = event.clientY + padding;
  const rect = tooltip.getBoundingClientRect();
  if (left + rect.width > window.innerWidth - 8) {
    left = Math.max(8, event.clientX - rect.width - padding);
  }
  if (top + rect.height > window.innerHeight - 8) {
    top = Math.max(8, event.clientY - rect.height - padding);
  }
  tooltip.style.left = `${left}px`;
  tooltip.style.top = `${top}px`;
}

/** Binds hover column highlights, live focus readouts, and floating tooltips on Rust-rendered SVGs. */
function initChartHoverInteractions(tooltip: HTMLElement): void {
  const panels = document.querySelectorAll<HTMLElement>("[data-chart-root]");
  for (const panel of panels) {
    const readout = panel.querySelector<HTMLElement>("[data-chart-readout]");
    const defaultReadout = readout?.dataset.defaultReadout ?? readout?.textContent ?? "";
    const columns = Array.from(panel.querySelectorAll<SVGElement>("[data-chart-col]"));

    for (const column of columns) {
      column.addEventListener("mouseenter", (event: MouseEvent) => {
        for (const other of columns) {
          other.classList.toggle("is-active", other === column);
        }
        const info = column.getAttribute("data-chart-readout") ?? defaultReadout;
        if (readout) {
          readout.textContent = info;
        }
        tooltip.textContent = column.getAttribute("data-tooltip") ?? info;
        tooltip.classList.add("is-visible");
        positionTooltip(tooltip, event);
      });
      column.addEventListener("mousemove", (event: MouseEvent) => {
        positionTooltip(tooltip, event);
      });
      column.addEventListener("mouseleave", () => {
        column.classList.remove("is-active");
        if (readout) {
          readout.textContent = defaultReadout;
        }
        tooltip.classList.remove("is-visible");
      });
    }
  }
}

/** Binds view-switching buttons for pre-rendered panel tabs (Timeline/YoY, Spend/Freq, Largest/Movers). */
function initPanelToggles(): void {
  const buttons = document.querySelectorAll<HTMLButtonElement>("[data-panel-toggle]");
  for (const button of buttons) {
    button.addEventListener("click", () => {
      const group = button.dataset.panelToggle;
      const target = button.dataset.panelTarget;
      if (!group || !target) {
        return;
      }
      for (const sibling of document.querySelectorAll<HTMLButtonElement>(`[data-panel-toggle="${group}"]`)) {
        sibling.classList.toggle("is-active", sibling.dataset.panelTarget === target);
      }
      for (const view of document.querySelectorAll<HTMLElement>(`[data-panel-view="${group}"]`)) {
        view.classList.toggle("hidden", view.dataset.panelName !== target);
      }
    });
  }
}

/** Extracts typed row metadata from Rust-rendered `<tr data-tx-row="1">` elements. */
function readTransactionRows(tbody: HTMLElement): BoundTransactionRow[] {
  const rows: BoundTransactionRow[] = [];
  for (const element of tbody.querySelectorAll<HTMLTableRowElement>('tr[data-tx-row="1"]')) {
    rows.push({
      element,
      data: {
        year: Number(element.dataset.year ?? "0"),
        date: element.dataset.date ?? "",
        name: element.dataset.name ?? "",
        rawName: element.dataset.raw ?? "",
        category: element.dataset.category ?? "",
        cents: Number(element.dataset.cents ?? "0"),
        isDj: element.dataset.dj === "1",
      },
    });
  }
  return rows;
}

/** Bootstraps all lightweight report interactions inside the current document. */
function initReport(): void {
  document.getElementById("btn-theme")?.addEventListener("click", () => {
    const nextDark = !document.documentElement.classList.contains("dark");
    document.documentElement.classList.toggle("dark", nextDark);
    try {
      localStorage.setItem(THEME_STORAGE_KEY, nextDark ? "dark" : "light");
    } catch {
      // Ignore storage errors in restricted offline browser contexts.
    }
    syncThemeButtonLabel();
  });
  syncThemeButtonLabel();

  document.getElementById("btn-print")?.addEventListener("click", () => {
    window.print();
  });

  const tooltip = document.getElementById("floating-tooltip");
  if (tooltip) {
    initChartHoverInteractions(tooltip);
  }
  initPanelToggles();

  const tbody = document.getElementById("transactions-tbody");
  if (!tbody) {
    return;
  }
  const tableBody: HTMLElement = tbody;

  const allRows = readTransactionRows(tableBody);
  const filter: TableFilter = {
    selectedYears: new Set<number>(),
    category: "",
    search: "",
    djOnly: false,
  };
  let sortField: SortField = "date";
  let sortDir: SortDirection = "desc";
  let page = 0;
  let showAllRows = false;

  const emptyMessageRow = document.createElement("tr");
  const emptyCell = document.createElement("td");
  emptyCell.colSpan = 4;
  emptyCell.className = "empty-state";
  emptyCell.textContent = "No transactions match the active filters.";
  emptyMessageRow.appendChild(emptyCell);

  function getMatchingSortedRows(): BoundTransactionRow[] {
    return allRows
      .filter((entry) => matchesTableFilter(entry.data, filter))
      .toSorted((left, right) => compareTransactionRows(left.data, right.data, sortField, sortDir));
  }

  function updateTable(): void {
    const matching = getMatchingSortedRows();
    const totalPages = Math.max(1, Math.ceil(matching.length / PAGE_SIZE));
    if (page >= totalPages) {
      page = totalPages - 1;
    }

    const visibleSlice = showAllRows ? matching : matching.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
    const fragment = document.createDocumentFragment();
    if (visibleSlice.length === 0) {
      fragment.appendChild(emptyMessageRow);
    } else {
      for (const entry of visibleSlice) {
        fragment.appendChild(entry.element);
      }
    }
    tableBody.replaceChildren(fragment);

    const readout = document.getElementById("transactions-readout");
    if (readout) {
      readout.textContent = `${matching.length} matching transaction${matching.length === 1 ? "" : "s"}`;
    }
    const pageInfo = document.getElementById("transactions-page-info");
    if (pageInfo) {
      pageInfo.textContent = showAllRows
        ? `Showing all ${matching.length} rows`
        : `Page ${page + 1} of ${totalPages} (${matching.length} rows)`;
    }

    const prevButton = document.getElementById("btn-prev-page");
    if (prevButton instanceof HTMLButtonElement) {
      prevButton.disabled = showAllRows || page === 0;
    }
    const nextButton = document.getElementById("btn-next-page");
    if (nextButton instanceof HTMLButtonElement) {
      nextButton.disabled = showAllRows || page >= totalPages - 1;
    }
    const toggleAllButton = document.getElementById("btn-toggle-all");
    if (toggleAllButton) {
      toggleAllButton.textContent = showAllRows ? "Paginate" : "Show All";
    }

    for (const button of document.querySelectorAll<HTMLButtonElement>("[data-year-filter]")) {
      const value = button.dataset.yearFilter;
      if (value === "all") {
        button.classList.toggle("is-active", filter.selectedYears.size === 0);
      } else if (value) {
        button.classList.toggle("is-active", filter.selectedYears.has(Number(value)));
      }
    }

    const categorySelect = document.getElementById("category-filter");
    if (categorySelect instanceof HTMLSelectElement) {
      categorySelect.value = filter.category;
    }
    for (const catRow of document.querySelectorAll<HTMLElement>(".cat-row[data-filter-category]")) {
      catRow.classList.toggle(
        "is-selected",
        catRow.dataset.filterCategory === filter.category && filter.category !== "",
      );
    }
    document.getElementById("btn-dj-only")?.classList.toggle("is-dj-active", filter.djOnly);

    for (const header of document.querySelectorAll<HTMLTableCellElement>("#transactions-table th[data-sort]")) {
      const field = header.dataset.sort as SortField | undefined;
      if (!field) {
        continue;
      }
      const base =
        field === "date" ? "Date" : field === "name" ? "Merchant" : field === "category" ? "Category" : "Amount";
      header.textContent = field === sortField ? `${base}${sortDir === "asc" ? " ↑" : " ↓"}` : base;
    }
  }

  for (const button of document.querySelectorAll<HTMLButtonElement>("[data-year-filter]")) {
    button.addEventListener("click", () => {
      const value = button.dataset.yearFilter;
      if (value === "all") {
        filter.selectedYears.clear();
      } else if (value) {
        const year = Number(value);
        if (filter.selectedYears.has(year)) {
          filter.selectedYears.delete(year);
        } else {
          filter.selectedYears.add(year);
        }
      }
      page = 0;
      updateTable();
    });
  }

  document.getElementById("category-filter")?.addEventListener("change", (event) => {
    if (event.target instanceof HTMLSelectElement) {
      filter.category = event.target.value;
      page = 0;
      updateTable();
    }
  });

  document.getElementById("merchant-search")?.addEventListener("input", (event) => {
    if (event.target instanceof HTMLInputElement) {
      filter.search = event.target.value;
      page = 0;
      updateTable();
    }
  });

  document.getElementById("btn-dj-only")?.addEventListener("click", () => {
    filter.djOnly = !filter.djOnly;
    page = 0;
    updateTable();
  });

  document.getElementById("btn-reset-filters")?.addEventListener("click", () => {
    filter.selectedYears.clear();
    filter.category = "";
    filter.search = "";
    filter.djOnly = false;
    page = 0;
    const searchInput = document.getElementById("merchant-search");
    if (searchInput instanceof HTMLInputElement) {
      searchInput.value = "";
    }
    updateTable();
  });

  for (const trigger of document.querySelectorAll<Element>("[data-filter-category]")) {
    trigger.addEventListener("click", () => {
      const category = trigger.getAttribute("data-filter-category") ?? "";
      filter.category = filter.category === category ? "" : category;
      page = 0;
      updateTable();
    });
  }

  for (const trigger of document.querySelectorAll<Element>("[data-filter-merchant]")) {
    trigger.addEventListener("click", () => {
      const merchant = trigger.getAttribute("data-filter-merchant") ?? "";
      filter.search = filter.search === merchant ? "" : merchant;
      const searchInput = document.getElementById("merchant-search");
      if (searchInput instanceof HTMLInputElement) {
        searchInput.value = filter.search;
      }
      page = 0;
      updateTable();
    });
  }

  document.getElementById("btn-prev-page")?.addEventListener("click", () => {
    if (page > 0) {
      page -= 1;
      updateTable();
    }
  });
  document.getElementById("btn-next-page")?.addEventListener("click", () => {
    page += 1;
    updateTable();
  });
  document.getElementById("btn-toggle-all")?.addEventListener("click", () => {
    showAllRows = !showAllRows;
    updateTable();
  });

  for (const header of document.querySelectorAll<HTMLTableCellElement>("#transactions-table th[data-sort]")) {
    header.addEventListener("click", () => {
      const field = header.dataset.sort as SortField | undefined;
      if (!field) {
        return;
      }
      if (sortField === field) {
        sortDir = sortDir === "asc" ? "desc" : "asc";
      } else {
        sortField = field;
        sortDir = field === "name" || field === "category" ? "asc" : "desc";
      }
      updateTable();
    });
  }

  document.getElementById("btn-export-csv")?.addEventListener("click", () => {
    const csvContent = buildCsvFromRows(getMatchingSortedRows().map((entry) => entry.data));
    const blob = new Blob([csvContent], { type: "text/csv;charset=utf-8" });
    const objectUrl = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = objectUrl;
    anchor.download = "visaparse-filtered.csv";
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    URL.revokeObjectURL(objectUrl);
  });

  updateTable();
}

initReport();

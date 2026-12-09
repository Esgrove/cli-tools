/**
 * Browser entrypoint for the self-contained offline visaparse HTML report.
 *
 * Hydrates embedded JSON payload data, wires filter controls and theme persistence,
 * and renders KPIs, reconciliation alerts, interactive SVG charts, and transaction tables.
 */

import {
  type ChartContext,
  createHtmlElement,
  renderCategorySection,
  renderCumulativeChart,
  renderMonthlyChart,
  renderTopMerchantsChart,
  renderWeekdayChart,
  resolveCategoryColor,
} from "./charts";
import {
  buildFilteredCsv,
  computeMetrics,
  filterItems,
  formatDelta,
  formatEuro,
  sortItems,
} from "./metrics";
import type { ComputedMetrics, ReportItem, ReportPayload, ReportState, SortField } from "./types";

const THEME_STORAGE_KEY = "visaparse-theme";
const PAGE_SIZE = 100;

/** Parses the embedded `<script id="visaparse-data">` JSON payload. */
function readPayload(): ReportPayload {
  const dataElement = document.getElementById("visaparse-data");
  if (!dataElement?.textContent) {
    return {};
  }
  return JSON.parse(dataElement.textContent) as ReportPayload;
}

/** Updates theme toggle button text and accessibility label to match active theme. */
function syncThemeButtonLabel(): void {
  const button = document.getElementById("btn-theme");
  if (!button) {
    return;
  }
  const isDark = document.documentElement.classList.contains("dark");
  button.textContent = isDark ? "Light Theme" : "Dark Theme";
  button.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
}

/** Renders the multi-year summary table when more than one calendar year is active. */
function renderYearlyTable(metrics: ComputedMetrics): void {
  const panel = document.getElementById("yearly-panel");
  const tbody = document.querySelector("#yearly-table tbody");
  const readout = document.getElementById("yearly-readout");
  if (!panel || !tbody || !readout) {
    return;
  }
  if (metrics.yearly.length <= 1) {
    panel.classList.add("hidden");
    return;
  }
  panel.classList.remove("hidden");
  readout.textContent = `${metrics.yearly.length} years covered`;
  tbody.innerHTML = "";

  for (let i = 0; i < metrics.yearly.length; i += 1) {
    const row = metrics.yearly[i];
    if (!row) {
      continue;
    }
    const previous = i > 0 ? metrics.yearly[i - 1] : undefined;
    const tr = createHtmlElement("tr");
    tr.appendChild(createHtmlElement("td", { style: "font-weight:700" }, String(row.year)));
    tr.appendChild(createHtmlElement("td", { class: "num tone-highlight" }, formatEuro(row.net)));
    tr.appendChild(createHtmlElement("td", { class: "num" }, formatEuro(row.gross)));
    tr.appendChild(
      createHtmlElement("td", { class: "num tone-positive" }, formatEuro(row.refunds)),
    );
    tr.appendChild(createHtmlElement("td", { class: "num" }, String(row.count)));
    tr.appendChild(createHtmlElement("td", { class: "num" }, String(row.activeMonths)));
    tr.appendChild(createHtmlElement("td", { class: "num" }, formatEuro(row.monthlyAvg)));
    const delta = previous
      ? formatDelta(previous.net, row.net)
      : { text: "—", className: "tone-muted" };
    tr.appendChild(createHtmlElement("td", { class: `num ${delta.className}` }, delta.text));
    tbody.appendChild(tr);
  }
}

/** Bootstraps the interactive visaparse HTML report inside the current browser document. */
function initReport(): void {
  const payload = readPayload();
  const allItems: ReportItem[] = Array.isArray(payload.items) ? payload.items : [];
  const allYears = Array.from(new Set(allItems.map((item) => item.year))).toSorted((a, b) => a - b);
  const allCategories = Array.from(new Set(allItems.map((item) => item.category))).toSorted();
  const tooltipElement = document.getElementById("floating-tooltip");
  if (!tooltipElement) {
    return;
  }

  const state: ReportState = {
    selectedYears: new Set<number>(),
    category: "",
    search: "",
    djOnly: false,
    monthlyMode: "timeline",
    merchantMode: "spend",
    insightMode: "largest",
    sortField: "date",
    sortDir: "desc",
    page: 0,
    showAllRows: false,
  };

  const chartContext: ChartContext = {
    allYears,
    allCategories,
    tooltipElement,
    onSelectCategory: (category) => {
      state.category = category;
      state.page = 0;
      renderAll();
    },
    onSelectMerchant: (merchant) => {
      state.search = merchant;
      const searchInput = document.getElementById("merchant-search");
      if (searchInput instanceof HTMLInputElement) {
        searchInput.value = merchant;
      }
      state.page = 0;
      renderAll();
    },
  };

  function renderFilterControls(): void {
    const yearWrap = document.getElementById("year-filters");
    if (yearWrap) {
      yearWrap.innerHTML = "";
      yearWrap.appendChild(createHtmlElement("span", { class: "control-label" }, "Years"));

      const allButton = createHtmlElement(
        "button",
        {
          type: "button",
          class: `btn${state.selectedYears.size === 0 ? " is-active" : ""}`,
        },
        `All (${allYears.length})`,
      );
      allButton.addEventListener("click", () => {
        state.selectedYears.clear();
        state.page = 0;
        renderAll();
      });
      yearWrap.appendChild(allButton);

      for (const year of allYears) {
        const isActive = state.selectedYears.has(year);
        const button = createHtmlElement(
          "button",
          {
            type: "button",
            class: `btn${isActive ? " is-active" : ""}`,
          },
          String(year),
        );
        button.addEventListener("click", () => {
          if (state.selectedYears.has(year)) {
            state.selectedYears.delete(year);
          } else {
            state.selectedYears.add(year);
          }
          state.page = 0;
          renderAll();
        });
        yearWrap.appendChild(button);
      }
    }

    const select = document.getElementById("category-filter");
    if (select instanceof HTMLSelectElement) {
      if (select.options.length <= 1) {
        for (const category of allCategories) {
          select.appendChild(createHtmlElement("option", { value: category }, category));
        }
      }
      select.value = state.category;
    }

    const djButton = document.getElementById("btn-dj-only");
    djButton?.classList.toggle("is-dj-active", state.djOnly);
  }

  function renderHeaderAndKpis(metrics: ComputedMetrics): void {
    const rangePill = document.getElementById("header-range-pill");
    if (rangePill) {
      rangePill.textContent =
        metrics.earliest && metrics.latest ? `${metrics.earliest} .. ${metrics.latest}` : "No data";
    }
    const countPill = document.getElementById("header-count-pill");
    if (countPill) {
      countPill.textContent = `${metrics.totalCount} items · ${metrics.activeMonths} mo`;
    }

    const recon = payload.reconciliation ?? {
      warnings: [],
      statement_count: 0,
      matched_statements: 0,
      mismatched_statements: 0,
    };
    const reconPill = document.getElementById("header-recon-pill");
    if (reconPill) {
      if (recon.warnings.length > 0) {
        reconPill.classList.remove("hidden", "pill-positive");
        reconPill.classList.add(recon.mismatched_statements > 0 ? "pill-danger" : "pill-warning");
        reconPill.textContent = `${recon.warnings.length} notice${recon.warnings.length === 1 ? "" : "s"}`;
      } else if (recon.statement_count > 0) {
        reconPill.classList.remove("hidden", "pill-warning", "pill-danger");
        reconPill.classList.add("pill-positive");
        reconPill.textContent = `${recon.statement_count} statements ok`;
      } else {
        reconPill.classList.add("hidden");
      }
    }

    const kpiGrid = document.getElementById("kpi-grid");
    if (!kpiGrid) {
      return;
    }
    kpiGrid.innerHTML = "";
    const tiles = [
      {
        label: "Net Spending",
        value: formatEuro(metrics.net),
        sub: `${metrics.totalCount} transactions · ${metrics.uniqueMerchants} merchants`,
        toneClass: "tone-highlight",
      },
      {
        label: "Gross Purchases",
        value: formatEuro(metrics.gross),
        sub: `${metrics.purchaseCount} charges`,
        toneClass: "",
      },
      {
        label: "Refunds & Credits",
        value: formatEuro(metrics.refunds),
        sub: `${metrics.refundCount} refund${metrics.refundCount === 1 ? "" : "s"}`,
        toneClass: "tone-positive",
      },
      {
        label: "Monthly Average",
        value: formatEuro(metrics.monthlyAvg),
        sub: `across ${metrics.activeMonths} active month${metrics.activeMonths === 1 ? "" : "s"}`,
        toneClass: "tone-teal",
      },
      {
        label: "Median / P90 Ticket",
        value: metrics.median !== null ? formatEuro(metrics.median) : "—",
        sub: `P90 ${metrics.p90 !== null ? formatEuro(metrics.p90) : "—"}`,
        toneClass: "tone-accent",
      },
      {
        label: "DJ Sheet Share",
        value: formatEuro(metrics.djNet),
        sub: `${metrics.djShare.toFixed(1)}% · ${metrics.djCount} items`,
        toneClass: "tone-purple",
      },
    ];

    for (const tile of tiles) {
      const box = createHtmlElement("div", { class: "kpi-tile" });
      box.appendChild(createHtmlElement("div", { class: "kpi-label" }, tile.label));
      box.appendChild(
        createHtmlElement("div", { class: `kpi-value ${tile.toneClass}`.trim() }, tile.value),
      );
      box.appendChild(createHtmlElement("div", { class: "kpi-sub" }, tile.sub));
      kpiGrid.appendChild(box);
    }
  }

  function renderReconciliation(): void {
    const warnings = payload.reconciliation?.warnings ?? [];
    const panel = document.getElementById("reconciliation-panel");
    const list = document.getElementById("reconciliation-list");
    const summary = document.getElementById("reconciliation-summary");
    if (!panel || !list || !summary) {
      return;
    }
    if (warnings.length === 0) {
      panel.classList.add("hidden");
      return;
    }

    panel.classList.remove("hidden");
    summary.textContent = `${warnings.length} reconciliation notice(s)`;
    list.innerHTML = "";

    for (const warning of warnings) {
      const row = createHtmlElement("div", { class: "alert-item" });
      if (warning.kind === "total_mismatch") {
        row.appendChild(createHtmlElement("span", { class: "pill pill-danger" }, "MISMATCH"));
        row.appendChild(
          createHtmlElement(
            "span",
            {},
            `${warning.source_path}: declared ${formatEuro(warning.declared_cents)} vs parsed ${formatEuro(warning.parsed_cents)} (diff ${formatEuro(warning.difference_cents)})`,
          ),
        );
      } else if (warning.kind === "duplicate_statement") {
        row.appendChild(createHtmlElement("span", { class: "pill pill-warning" }, "DUPLICATE"));
        row.appendChild(
          createHtmlElement(
            "span",
            {},
            `${warning.source_path} duplicates ${warning.existing_path}`,
          ),
        );
      } else if (warning.kind === "missing_months") {
        row.appendChild(createHtmlElement("span", { class: "pill pill-warning" }, "GAP"));
        const labels = warning.missing
          .map(
            (entry) =>
              `${entry.year}-${entry.month < 10 ? `0${entry.month}` : String(entry.month)}`,
          )
          .join(", ");
        row.appendChild(createHtmlElement("span", {}, `Missing statement month(s): ${labels}`));
      }
      list.appendChild(row);
    }
  }

  function renderInsights(metrics: ComputedMetrics): void {
    const recurringBody = document.querySelector("#recurring-table tbody");
    const recurringReadout = document.getElementById("recurring-readout");
    const recurring = payload.recurring ?? [];
    if (recurringBody && recurringReadout) {
      recurringBody.innerHTML = "";
      if (recurring.length === 0) {
        recurringReadout.textContent = "none detected";
        const emptyRow = createHtmlElement("tr");
        emptyRow.appendChild(
          createHtmlElement(
            "td",
            { colspan: "6", class: "empty-state" },
            "No recurring subscriptions detected (requires 3+ months).",
          ),
        );
        recurringBody.appendChild(emptyRow);
      } else {
        const annualSum = recurring.reduce((sum, entry) => sum + entry.estimated_annual_cents, 0);
        recurringReadout.textContent = `${recurring.length} detected · est. ${formatEuro(annualSum)}/yr`;
        for (const entry of recurring.slice(0, 15)) {
          const tr = createHtmlElement("tr");
          const nameCell = createHtmlElement("td");
          const link = createHtmlElement("span", { class: "merchant-link" }, entry.name);
          link.addEventListener("click", () => {
            chartContext.onSelectMerchant(entry.name);
          });
          nameCell.appendChild(link);
          tr.appendChild(nameCell);
          tr.appendChild(createHtmlElement("td", {}, entry.category));
          tr.appendChild(createHtmlElement("td", { class: "num" }, String(entry.distinct_months)));
          tr.appendChild(
            createHtmlElement("td", { class: "num" }, formatEuro(entry.typical_amount_cents)),
          );
          tr.appendChild(
            createHtmlElement(
              "td",
              { class: "num tone-teal" },
              formatEuro(entry.estimated_monthly_cents),
            ),
          );
          tr.appendChild(
            createHtmlElement(
              "td",
              { class: "num tone-highlight" },
              formatEuro(entry.estimated_annual_cents),
            ),
          );
          recurringBody.appendChild(tr);
        }
      }
    }

    const movers = payload.yoy_movers ?? [];
    const btnLargest = document.getElementById("btn-insight-largest");
    const btnMovers = document.getElementById("btn-insight-movers");
    const head = document.querySelector("#insight-table thead");
    const body = document.querySelector("#insight-table tbody");
    const title = document.getElementById("right-insight-title");
    const readout = document.getElementById("insight-readout");
    if (!btnLargest || !btnMovers || !head || !body || !title || !readout) {
      return;
    }

    btnMovers.classList.toggle("hidden", movers.length === 0);
    if (movers.length === 0) {
      state.insightMode = "largest";
    }
    btnLargest.classList.toggle("is-active", state.insightMode === "largest");
    btnMovers.classList.toggle("is-active", state.insightMode === "movers");

    head.innerHTML = "";
    body.innerHTML = "";

    const firstMover = movers[0];
    if (state.insightMode === "movers" && firstMover) {
      title.textContent = "YoY Merchant Movers";
      readout.textContent = `${firstMover.current_year} vs ${firstMover.previous_year}`;
      const headerRow = createHtmlElement("tr");
      const headers = [
        "Merchant",
        String(firstMover.previous_year),
        String(firstMover.current_year),
        "Change",
      ];
      headers.forEach((heading, idx) => {
        headerRow.appendChild(createHtmlElement("th", { class: idx > 0 ? "num" : "" }, heading));
      });
      head.appendChild(headerRow);
      for (const mover of movers.slice(0, 15)) {
        const tr = createHtmlElement("tr");
        tr.appendChild(createHtmlElement("td", {}, mover.name));
        tr.appendChild(
          createHtmlElement("td", { class: "num tone-muted" }, formatEuro(mover.previous_cents)),
        );
        tr.appendChild(createHtmlElement("td", { class: "num" }, formatEuro(mover.current_cents)));
        const deltaClass = mover.delta_cents > 0 ? "tone-danger" : "tone-positive";
        const prefix = mover.delta_cents > 0 ? "+" : "";
        tr.appendChild(
          createHtmlElement(
            "td",
            { class: `num ${deltaClass}` },
            `${prefix}${formatEuro(mover.delta_cents)}`,
          ),
        );
        body.appendChild(tr);
      }
      return;
    }

    title.textContent = "Largest Purchases";
    readout.textContent = `top ${metrics.largest.length}`;
    const headerRow = createHtmlElement("tr");
    ["Date", "Merchant", "Category", "Amount"].forEach((heading, idx) => {
      headerRow.appendChild(createHtmlElement("th", { class: idx === 3 ? "num" : "" }, heading));
    });
    head.appendChild(headerRow);

    if (metrics.largest.length === 0) {
      const emptyRow = createHtmlElement("tr");
      emptyRow.appendChild(
        createHtmlElement(
          "td",
          { colspan: "4", class: "empty-state" },
          "No positive purchases match the filter.",
        ),
      );
      body.appendChild(emptyRow);
      return;
    }

    for (const item of metrics.largest) {
      const tr = createHtmlElement("tr");
      tr.appendChild(createHtmlElement("td", { class: "tone-muted" }, item.date));
      tr.appendChild(createHtmlElement("td", {}, item.name));
      tr.appendChild(createHtmlElement("td", {}, item.category));
      tr.appendChild(
        createHtmlElement("td", { class: "num tone-highlight" }, formatEuro(item.sum_cents)),
      );
      body.appendChild(tr);
    }
  }

  function renderTransactionsTable(filtered: readonly ReportItem[]): void {
    const sorted = sortItems(filtered, state.sortField, state.sortDir);
    const totalPages = Math.max(1, Math.ceil(sorted.length / PAGE_SIZE));
    if (state.page >= totalPages) {
      state.page = totalPages - 1;
    }
    const pageSlice = state.showAllRows
      ? sorted
      : sorted.slice(state.page * PAGE_SIZE, (state.page + 1) * PAGE_SIZE);

    const tbody = document.querySelector("#transactions-table tbody");
    if (tbody) {
      tbody.innerHTML = "";
      if (pageSlice.length === 0) {
        const emptyRow = createHtmlElement("tr");
        emptyRow.appendChild(
          createHtmlElement(
            "td",
            { colspan: "4", class: "empty-state" },
            "No transactions match the active filters.",
          ),
        );
        tbody.appendChild(emptyRow);
      } else {
        for (const item of pageSlice) {
          const tr = createHtmlElement("tr");
          tr.appendChild(createHtmlElement("td", { class: "tone-muted" }, item.date));

          const nameCell = createHtmlElement("td");
          const link = createHtmlElement(
            "span",
            { class: "merchant-link", title: item.raw_name },
            item.name,
          );
          link.addEventListener("click", () => {
            chartContext.onSelectMerchant(item.name);
          });
          nameCell.appendChild(link);
          tr.appendChild(nameCell);

          const categoryCell = createHtmlElement("td");
          const badge = createHtmlElement("span", { class: "cat-badge" });
          badge.appendChild(
            createHtmlElement("span", {
              class: "legend-swatch",
              style: `background:${resolveCategoryColor(allCategories, item.category)}`,
            }),
          );
          badge.appendChild(createHtmlElement("span", {}, item.category));
          categoryCell.appendChild(badge);
          tr.appendChild(categoryCell);

          const amountClass = item.sum_cents < 0 ? "num tone-positive" : "num";
          tr.appendChild(
            createHtmlElement("td", { class: amountClass }, formatEuro(item.sum_cents)),
          );
          tbody.appendChild(tr);
        }
      }
    }

    const readout = document.getElementById("transactions-readout");
    if (readout) {
      readout.textContent = `${sorted.length} matching transaction${sorted.length === 1 ? "" : "s"}`;
    }
    const pageInfo = document.getElementById("transactions-page-info");
    if (pageInfo) {
      pageInfo.textContent = state.showAllRows
        ? `Showing all ${sorted.length} rows`
        : `Page ${state.page + 1} of ${totalPages} (${sorted.length} rows)`;
    }

    const prevButton = document.getElementById("btn-prev-page");
    if (prevButton instanceof HTMLButtonElement) {
      prevButton.disabled = state.showAllRows || state.page === 0;
    }
    const nextButton = document.getElementById("btn-next-page");
    if (nextButton instanceof HTMLButtonElement) {
      nextButton.disabled = state.showAllRows || state.page >= totalPages - 1;
    }
    const toggleAllButton = document.getElementById("btn-toggle-all");
    if (toggleAllButton) {
      toggleAllButton.textContent = state.showAllRows ? "Paginate" : "Show All";
    }

    const headers = document.querySelectorAll<HTMLTableCellElement>(
      "#transactions-table th[data-sort]",
    );
    for (const header of headers) {
      const field = header.getAttribute("data-sort") as SortField | null;
      if (!field) {
        continue;
      }
      const baseLabel =
        field === "date"
          ? "Date"
          : field === "name"
            ? "Merchant"
            : field === "category"
              ? "Category"
              : "Amount";
      header.textContent =
        field === state.sortField
          ? `${baseLabel}${state.sortDir === "asc" ? " ↑" : " ↓"}`
          : baseLabel;
    }
  }

  function exportFilteredCsv(): void {
    const csvContent = buildFilteredCsv(filterItems(allItems, state));
    const blob = new Blob([csvContent], { type: "text/csv;charset=utf-8" });
    const objectUrl = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = objectUrl;
    anchor.download = "visaparse-filtered.csv";
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
    URL.revokeObjectURL(objectUrl);
  }

  function renderAll(): void {
    const filtered = filterItems(allItems, state);
    const metrics = computeMetrics(filtered);
    renderFilterControls();
    renderHeaderAndKpis(metrics);
    renderReconciliation();
    renderYearlyTable(metrics);
    renderMonthlyChart(metrics, state, chartContext);
    renderCumulativeChart(metrics, chartContext);
    renderCategorySection(metrics, state, chartContext);
    renderWeekdayChart(metrics, chartContext);
    renderTopMerchantsChart(metrics, state, chartContext);
    renderInsights(metrics);
    renderTransactionsTable(filtered);
  }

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

  document.getElementById("btn-print")?.addEventListener("click", () => {
    window.print();
  });
  document.getElementById("btn-export-csv")?.addEventListener("click", exportFilteredCsv);

  document.getElementById("category-filter")?.addEventListener("change", (event) => {
    if (event.target instanceof HTMLSelectElement) {
      state.category = event.target.value;
      state.page = 0;
      renderAll();
    }
  });

  document.getElementById("merchant-search")?.addEventListener("input", (event) => {
    if (event.target instanceof HTMLInputElement) {
      state.search = event.target.value;
      state.page = 0;
      renderAll();
    }
  });

  document.getElementById("btn-dj-only")?.addEventListener("click", () => {
    state.djOnly = !state.djOnly;
    state.page = 0;
    renderAll();
  });

  document.getElementById("btn-reset-filters")?.addEventListener("click", () => {
    state.selectedYears.clear();
    state.category = "";
    state.search = "";
    state.djOnly = false;
    state.page = 0;
    const searchInput = document.getElementById("merchant-search");
    if (searchInput instanceof HTMLInputElement) {
      searchInput.value = "";
    }
    renderAll();
  });

  document.getElementById("btn-monthly-timeline")?.addEventListener("click", () => {
    state.monthlyMode = "timeline";
    renderAll();
  });
  document.getElementById("btn-monthly-yoy")?.addEventListener("click", () => {
    state.monthlyMode = "yoy";
    renderAll();
  });
  document.getElementById("btn-merchants-spend")?.addEventListener("click", () => {
    state.merchantMode = "spend";
    renderAll();
  });
  document.getElementById("btn-merchants-freq")?.addEventListener("click", () => {
    state.merchantMode = "freq";
    renderAll();
  });
  document.getElementById("btn-insight-largest")?.addEventListener("click", () => {
    state.insightMode = "largest";
    renderAll();
  });
  document.getElementById("btn-insight-movers")?.addEventListener("click", () => {
    state.insightMode = "movers";
    renderAll();
  });

  document.getElementById("btn-prev-page")?.addEventListener("click", () => {
    if (state.page > 0) {
      state.page -= 1;
      renderTransactionsTable(filterItems(allItems, state));
    }
  });
  document.getElementById("btn-next-page")?.addEventListener("click", () => {
    state.page += 1;
    renderTransactionsTable(filterItems(allItems, state));
  });
  document.getElementById("btn-toggle-all")?.addEventListener("click", () => {
    state.showAllRows = !state.showAllRows;
    renderTransactionsTable(filterItems(allItems, state));
  });

  const sortableHeaders = document.querySelectorAll<HTMLTableCellElement>(
    "#transactions-table th[data-sort]",
  );
  for (const header of sortableHeaders) {
    header.addEventListener("click", () => {
      const field = header.getAttribute("data-sort") as SortField | null;
      if (!field) {
        return;
      }
      if (state.sortField === field) {
        state.sortDir = state.sortDir === "asc" ? "desc" : "asc";
      } else {
        state.sortField = field;
        state.sortDir = field === "name" || field === "category" ? "asc" : "desc";
      }
      renderTransactionsTable(filterItems(allItems, state));
    });
  }

  const footerTimestamp = document.getElementById("footer-generated-at");
  if (footerTimestamp) {
    footerTimestamp.textContent = payload.generated_at ? `Generated ${payload.generated_at}` : "";
  }
  syncThemeButtonLabel();
  renderAll();
}

initReport();

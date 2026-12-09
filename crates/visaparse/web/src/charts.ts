/**
 * Interactive SVG chart builders and floating tooltip helpers for the visaparse HTML report.
 *
 * Renders monthly spending (timeline and YoY overlay), cumulative spending curves,
 * category donut and filterable list, weekday distribution, and top merchant bars.
 */

import { MONTH_SHORT_NAMES, formatCompactEuro, formatEuro } from "./metrics";
import type { ComputedMetrics, MonthlyBucket, ReportState } from "./types";

const SVG_NS = "http://www.w3.org/2000/svg";

export const SERIES_COLORS = [
  "hsl(var(--accent))",
  "hsl(var(--teal))",
  "hsl(var(--highlight))",
  "hsl(var(--purple))",
  "hsl(var(--positive))",
  "hsl(var(--series-magenta))",
  "hsl(var(--series-amber))",
  "hsl(var(--series-lime))",
  "hsl(var(--series-coral))",
  "hsl(var(--muted-foreground))",
] as const;

export interface ChartContext {
  allYears: readonly number[];
  allCategories: readonly string[];
  tooltipElement: HTMLElement;
  onSelectCategory: (category: string) => void;
  onSelectMerchant: (merchant: string) => void;
}

/** Creates an HTML element with optional attributes and safe text content. */
export function createHtmlElement<TagName extends keyof HTMLElementTagNameMap>(
  tag: TagName,
  attributes?: Record<string, string>,
  text?: string | number | null,
): HTMLElementTagNameMap[TagName] {
  const node = document.createElement(tag);
  if (attributes) {
    for (const [key, value] of Object.entries(attributes)) {
      if (key === "class") {
        node.className = value;
      } else {
        node.setAttribute(key, value);
      }
    }
  }
  if (text !== undefined && text !== null) {
    node.textContent = String(text);
  }
  return node;
}

/** Creates an SVG element in the standard SVG namespace with optional attributes and text. */
function createSvgElement(
  tag: string,
  attributes?: Record<string, string | number>,
  text?: string | number | null,
): SVGElement {
  const node = document.createElementNS(SVG_NS, tag);
  if (attributes) {
    for (const [key, value] of Object.entries(attributes)) {
      node.setAttribute(key, String(value));
    }
  }
  if (text !== undefined && text !== null) {
    node.textContent = String(text);
  }
  return node;
}

/** Resolves a deterministic series color for a spending category name. */
export function resolveCategoryColor(allCategories: readonly string[], name: string): string {
  const index = allCategories.indexOf(name);
  const safeIndex = index < 0 ? 0 : index;
  return SERIES_COLORS[safeIndex % SERIES_COLORS.length] ?? SERIES_COLORS[0];
}

/** Resolves a deterministic series color for a calendar year. */
export function resolveYearColor(allYears: readonly number[], year: number): string {
  const index = allYears.indexOf(year);
  const safeIndex = index < 0 ? 0 : index;
  return SERIES_COLORS[safeIndex % SERIES_COLORS.length] ?? SERIES_COLORS[0];
}

/** Positions the floating tooltip near the pointer without clipping viewport bounds. */
function positionTooltip(tooltipElement: HTMLElement, event: MouseEvent): void {
  const padding = 12;
  let left = event.clientX + padding;
  let top = event.clientY + padding;
  const rect = tooltipElement.getBoundingClientRect();
  if (left + rect.width > window.innerWidth - 8) {
    left = Math.max(8, event.clientX - rect.width - padding);
  }
  if (top + rect.height > window.innerHeight - 8) {
    top = Math.max(8, event.clientY - rect.height - padding);
  }
  tooltipElement.style.left = `${left}px`;
  tooltipElement.style.top = `${top}px`;
}

/** Binds hover column highlights, live readout updates, and floating tooltips on an SVG chart. */
function bindChartHover(
  svg: SVGElement,
  readoutElement: HTMLElement,
  defaultText: string,
  tooltipElement: HTMLElement,
): void {
  const columns = Array.from(svg.querySelectorAll<SVGGElement>("[data-chart-col]"));
  for (const column of columns) {
    column.addEventListener("mouseenter", (event: MouseEvent) => {
      for (const other of columns) {
        other.classList.toggle("is-active", other === column);
      }
      const info = column.getAttribute("data-chart-readout") ?? defaultText;
      readoutElement.textContent = info;
      tooltipElement.textContent = column.getAttribute("data-tooltip") ?? info;
      tooltipElement.classList.add("is-visible");
      positionTooltip(tooltipElement, event);
    });
    column.addEventListener("mousemove", (event: MouseEvent) => {
      positionTooltip(tooltipElement, event);
    });
    column.addEventListener("mouseleave", () => {
      column.classList.remove("is-active");
      readoutElement.textContent = defaultText;
      tooltipElement.classList.remove("is-visible");
    });
  }
}

/** Appends a legend swatch item to a chart legend container. */
function appendLegendItem(container: HTMLElement, color: string, label: string): void {
  const item = createHtmlElement("span", { class: "legend-item" });
  item.appendChild(
    createHtmlElement("span", { class: "legend-swatch", style: `background:${color}` }),
  );
  item.appendChild(createHtmlElement("span", {}, label));
  container.appendChild(item);
}

/** Renders the monthly spending chart in timeline mode or grouped YoY overlay mode. */
export function renderMonthlyChart(
  metrics: ComputedMetrics,
  state: ReportState,
  context: ChartContext,
): void {
  const container = document.getElementById("monthly-chart");
  const legend = document.getElementById("monthly-legend");
  const readout = document.getElementById("monthly-readout");
  const btnTimeline = document.getElementById("btn-monthly-timeline");
  const btnYoy = document.getElementById("btn-monthly-yoy");
  if (!container || !legend || !readout || !btnTimeline || !btnYoy) {
    return;
  }

  const multiYear = metrics.yearly.length > 1;
  btnTimeline.classList.toggle("hidden", !multiYear);
  btnYoy.classList.toggle("hidden", !multiYear);
  if (!multiYear) {
    state.monthlyMode = "timeline";
  }
  btnTimeline.classList.toggle("is-active", state.monthlyMode === "timeline");
  btnYoy.classList.toggle("is-active", state.monthlyMode === "yoy");

  container.innerHTML = "";
  legend.innerHTML = "";

  if (metrics.monthly.length === 0) {
    container.appendChild(
      createHtmlElement(
        "div",
        { class: "empty-state" },
        "No monthly data for the current filters.",
      ),
    );
    return;
  }

  const width = 640;
  const height = 240;
  const padLeft = 56;
  const padRight = 16;
  const padTop = 16;
  const padBottom = 34;
  const plotWidth = width - padLeft - padRight;
  const plotHeight = height - padTop - padBottom;
  const svg = createSvgElement("svg", { viewBox: `0 0 ${width} ${height}`, class: "chart-svg" });

  if (state.monthlyMode === "yoy" && multiYear) {
    const years = metrics.yearly.map((entry) => entry.year);
    const grid = new Map<string, MonthlyBucket>();
    let maxVal = 100;
    for (const month of metrics.monthly) {
      grid.set(`${month.year}-${month.month}`, month);
      if (month.net > maxVal) {
        maxVal = month.net;
      }
    }

    for (let tick = 0; tick <= 4; tick += 1) {
      const value = (maxVal / 4) * tick;
      const yPos = padTop + plotHeight - (value / maxVal) * plotHeight;
      svg.appendChild(
        createSvgElement("line", {
          x1: padLeft,
          y1: yPos,
          x2: width - padRight,
          y2: yPos,
          class: "chart-grid-line",
        }),
      );
      svg.appendChild(
        createSvgElement(
          "text",
          { x: padLeft - 6, y: yPos + 3, "text-anchor": "end", class: "chart-axis-label" },
          formatCompactEuro(value),
        ),
      );
    }

    const groupWidth = plotWidth / 12;
    const innerWidth = Math.max(4, (groupWidth - 8) / years.length);
    for (let monthIndex = 1; monthIndex <= 12; monthIndex += 1) {
      const groupX = padLeft + (monthIndex - 1) * groupWidth;
      const monthName = MONTH_SHORT_NAMES[monthIndex - 1] ?? String(monthIndex);
      const groupNode = createSvgElement("g", { "data-chart-col": "1" });
      const lines: string[] = [monthName];

      for (let yearIndex = 0; yearIndex < years.length; yearIndex += 1) {
        const year = years[yearIndex];
        if (year === undefined) {
          continue;
        }
        const record = grid.get(`${year}-${monthIndex}`);
        const net = record ? Math.max(0, record.net) : 0;
        const barHeight = (net / maxVal) * plotHeight;
        const barX = groupX + 4 + yearIndex * innerWidth;
        groupNode.appendChild(
          createSvgElement("rect", {
            x: barX,
            y: padTop + plotHeight - barHeight,
            width: Math.max(2, innerWidth - 1.5),
            height: Math.max(0, barHeight),
            rx: 2,
            fill: resolveYearColor(context.allYears, year),
            class: "chart-bar",
          }),
        );
        if (record) {
          lines.push(`${year}: ${formatEuro(record.net)} (${record.count}x)`);
        }
      }

      groupNode.appendChild(
        createSvgElement("rect", {
          x: groupX,
          y: padTop,
          width: groupWidth,
          height: plotHeight,
          class: "chart-hit",
        }),
      );
      groupNode.setAttribute("data-chart-readout", lines.join(" · "));
      groupNode.setAttribute("data-tooltip", lines.join("\n"));
      svg.appendChild(groupNode);
      svg.appendChild(
        createSvgElement(
          "text",
          {
            x: groupX + groupWidth / 2,
            y: height - 12,
            "text-anchor": "middle",
            class: "chart-axis-label",
          },
          monthName,
        ),
      );
    }

    for (const year of years) {
      appendLegendItem(legend, resolveYearColor(context.allYears, year), String(year));
    }
    container.appendChild(svg);
    bindChartHover(svg, readout, "Grouped Jan–Dec year-over-year spend", context.tooltipElement);
    return;
  }

  const maxNet = metrics.monthly.reduce(
    (highest, month) => Math.max(highest, month.net, month.rolling3m),
    100,
  );
  for (let step = 0; step <= 4; step += 1) {
    const tickValue = (maxNet / 4) * step;
    const tickY = padTop + plotHeight - (tickValue / maxNet) * plotHeight;
    svg.appendChild(
      createSvgElement("line", {
        x1: padLeft,
        y1: tickY,
        x2: width - padRight,
        y2: tickY,
        class: "chart-grid-line",
      }),
    );
    svg.appendChild(
      createSvgElement(
        "text",
        { x: padLeft - 6, y: tickY + 3, "text-anchor": "end", class: "chart-axis-label" },
        formatCompactEuro(tickValue),
      ),
    );
  }

  const colWidth = plotWidth / metrics.monthly.length;
  const barWidth = Math.max(4, Math.min(34, colWidth * 0.68));
  const labelStep = Math.max(1, Math.ceil(metrics.monthly.length / 10));
  const linePoints: string[] = [];

  for (let i = 0; i < metrics.monthly.length; i += 1) {
    const month = metrics.monthly[i];
    if (!month) {
      continue;
    }
    const centerX = padLeft + i * colWidth + colWidth / 2;
    const barHeight = (Math.max(0, month.net) / maxNet) * plotHeight;
    const barY = padTop + plotHeight - barHeight;
    const rollingY = padTop + plotHeight - (Math.max(0, month.rolling3m) / maxNet) * plotHeight;
    linePoints.push(`${centerX.toFixed(1)},${rollingY.toFixed(1)}`);

    const column = createSvgElement("g", {
      "data-chart-col": "1",
      "data-chart-readout": `${month.label} · ${formatEuro(month.net)} (${month.count}x) · 3m avg ${formatEuro(month.rolling3m)}`,
      "data-tooltip": `${month.label}\nNet: ${formatEuro(month.net)}\nPurchases: ${formatEuro(month.gross)}\nRefunds: ${formatEuro(month.refunds)}\n3m avg: ${formatEuro(month.rolling3m)} (${month.count} items)`,
    });
    column.appendChild(
      createSvgElement("rect", {
        x: centerX - barWidth / 2,
        y: barY,
        width: barWidth,
        height: Math.max(0, barHeight),
        rx: 2,
        fill: "hsl(var(--teal))",
        class: "chart-bar",
      }),
    );
    column.appendChild(
      createSvgElement("rect", {
        x: padLeft + i * colWidth,
        y: padTop,
        width: colWidth,
        height: plotHeight,
        class: "chart-hit",
      }),
    );
    svg.appendChild(column);

    if (i % labelStep === 0 || i === metrics.monthly.length - 1) {
      svg.appendChild(
        createSvgElement(
          "text",
          { x: centerX, y: height - 12, "text-anchor": "middle", class: "chart-axis-label" },
          month.label,
        ),
      );
    }
  }

  if (linePoints.length > 1) {
    svg.appendChild(
      createSvgElement("polyline", {
        points: linePoints.join(" "),
        fill: "none",
        stroke: "hsl(var(--highlight))",
        "stroke-width": 2,
        "pointer-events": "none",
      }),
    );
  }

  appendLegendItem(legend, "hsl(var(--teal))", "Monthly Net");
  appendLegendItem(legend, "hsl(var(--highlight))", "3-Month Rolling Avg");
  container.appendChild(svg);
  bindChartHover(svg, readout, "Hover a bar for monthly breakdown", context.tooltipElement);
}

/** Renders the cumulative spending curve, overlaying per-year trajectories when spanning multiple years. */
export function renderCumulativeChart(metrics: ComputedMetrics, context: ChartContext): void {
  const container = document.getElementById("cumulative-chart");
  const legend = document.getElementById("cumulative-legend");
  const readout = document.getElementById("cumulative-readout");
  if (!container || !legend || !readout) {
    return;
  }
  container.innerHTML = "";
  legend.innerHTML = "";

  if (metrics.monthly.length === 0) {
    container.appendChild(
      createHtmlElement("div", { class: "empty-state" }, "No data for cumulative curve."),
    );
    return;
  }

  const width = 640;
  const height = 240;
  const padLeft = 56;
  const padRight = 16;
  const padTop = 16;
  const padBottom = 34;
  const plotWidth = width - padLeft - padRight;
  const plotHeight = height - padTop - padBottom;
  const svg = createSvgElement("svg", { viewBox: `0 0 ${width} ${height}`, class: "chart-svg" });

  const years = metrics.yearly.map((entry) => entry.year);
  if (years.length > 1) {
    const perYear = new Map<number, number[]>();
    let maxCumulative = 100;
    for (const year of years) {
      let running = 0;
      const series: number[] = [];
      for (let monthNum = 1; monthNum <= 12; monthNum += 1) {
        const match = metrics.monthly.find(
          (entry) => entry.year === year && entry.month === monthNum,
        );
        if (match) {
          running += match.net;
        }
        series.push(running);
        if (running > maxCumulative) {
          maxCumulative = running;
        }
      }
      perYear.set(year, series);
    }

    for (let tick = 0; tick <= 4; tick += 1) {
      const value = (maxCumulative / 4) * tick;
      const yPos = padTop + plotHeight - (value / maxCumulative) * plotHeight;
      svg.appendChild(
        createSvgElement("line", {
          x1: padLeft,
          y1: yPos,
          x2: width - padRight,
          y2: yPos,
          class: "chart-grid-line",
        }),
      );
      svg.appendChild(
        createSvgElement(
          "text",
          { x: padLeft - 6, y: yPos + 3, "text-anchor": "end", class: "chart-axis-label" },
          formatCompactEuro(value),
        ),
      );
    }

    for (const year of years) {
      const series = perYear.get(year) ?? [];
      const points = series.map((value, idx) => {
        const xPos = padLeft + (idx / 11) * plotWidth;
        const yPos = padTop + plotHeight - (Math.max(0, value) / maxCumulative) * plotHeight;
        return `${xPos.toFixed(1)},${yPos.toFixed(1)}`;
      });
      svg.appendChild(
        createSvgElement("polyline", {
          points: points.join(" "),
          fill: "none",
          stroke: resolveYearColor(context.allYears, year),
          "stroke-width": 2.2,
        }),
      );
      appendLegendItem(legend, resolveYearColor(context.allYears, year), String(year));
    }

    for (let monthIdx = 0; monthIdx < 12; monthIdx += 1) {
      const centerX = padLeft + (monthIdx / 11) * plotWidth;
      const monthName = MONTH_SHORT_NAMES[monthIdx] ?? String(monthIdx + 1);
      const summary = [
        monthName,
        ...years.map((year) => `${year}: ${formatEuro(perYear.get(year)?.[monthIdx] ?? 0)}`),
      ];
      const column = createSvgElement("g", {
        "data-chart-col": "1",
        "data-chart-readout": summary.join(" · "),
        "data-tooltip": summary.join("\n"),
      });
      column.appendChild(
        createSvgElement("rect", {
          x: centerX - plotWidth / 24,
          y: padTop,
          width: plotWidth / 12,
          height: plotHeight,
          class: "chart-hit",
        }),
      );
      svg.appendChild(column);
      svg.appendChild(
        createSvgElement(
          "text",
          { x: centerX, y: height - 12, "text-anchor": "middle", class: "chart-axis-label" },
          monthName,
        ),
      );
    }

    container.appendChild(svg);
    bindChartHover(svg, readout, "Year-to-date cumulative trajectories", context.tooltipElement);
    return;
  }

  let runningTotal = 0;
  const points = metrics.monthly.map((month) => {
    runningTotal += month.net;
    return { label: month.label, cumulative: runningTotal, net: month.net };
  });
  const maxVal = Math.max(100, points.at(-1)?.cumulative ?? 0);

  for (let step = 0; step <= 4; step += 1) {
    const value = (maxVal / 4) * step;
    const gridY = padTop + plotHeight - (value / maxVal) * plotHeight;
    svg.appendChild(
      createSvgElement("line", {
        x1: padLeft,
        y1: gridY,
        x2: width - padRight,
        y2: gridY,
        class: "chart-grid-line",
      }),
    );
    svg.appendChild(
      createSvgElement(
        "text",
        { x: padLeft - 6, y: gridY + 3, "text-anchor": "end", class: "chart-axis-label" },
        formatCompactEuro(value),
      ),
    );
  }

  const coords = points.map((point, idx) => {
    const xPos =
      points.length === 1
        ? padLeft + plotWidth / 2
        : padLeft + (idx / (points.length - 1)) * plotWidth;
    const yPos = padTop + plotHeight - (Math.max(0, point.cumulative) / maxVal) * plotHeight;
    return { x: xPos, y: yPos, point };
  });

  const firstCoord = coords[0];
  const lastCoord = coords.at(-1);
  if (coords.length > 1 && firstCoord && lastCoord) {
    const areaPath = [
      `M ${firstCoord.x} ${padTop + plotHeight}`,
      ...coords.map((coord) => `L ${coord.x.toFixed(1)} ${coord.y.toFixed(1)}`),
      `L ${lastCoord.x} ${padTop + plotHeight} Z`,
    ].join(" ");
    svg.appendChild(createSvgElement("path", { d: areaPath, fill: "hsl(var(--accent) / 0.12)" }));
    svg.appendChild(
      createSvgElement("polyline", {
        points: coords.map((coord) => `${coord.x.toFixed(1)},${coord.y.toFixed(1)}`).join(" "),
        fill: "none",
        stroke: "hsl(var(--accent))",
        "stroke-width": 2.2,
      }),
    );
  }

  const labelStep = Math.max(1, Math.ceil(coords.length / 8));
  for (let i = 0; i < coords.length; i += 1) {
    const coord = coords[i];
    if (!coord) {
      continue;
    }
    const column = createSvgElement("g", {
      "data-chart-col": "1",
      "data-chart-readout": `${coord.point.label} · Cumulative ${formatEuro(coord.point.cumulative)} (+${formatEuro(coord.point.net)})`,
      "data-tooltip": `${coord.point.label}\nCumulative: ${formatEuro(coord.point.cumulative)}\nMonth net: ${formatEuro(coord.point.net)}`,
    });
    column.appendChild(
      createSvgElement("circle", {
        cx: coord.x,
        cy: coord.y,
        r: 3.5,
        fill: "hsl(var(--accent))",
        class: "chart-bar",
      }),
    );
    column.appendChild(
      createSvgElement("circle", { cx: coord.x, cy: coord.y, r: 12, class: "chart-hit" }),
    );
    svg.appendChild(column);

    if (i % labelStep === 0 || i === coords.length - 1) {
      svg.appendChild(
        createSvgElement(
          "text",
          { x: coord.x, y: height - 12, "text-anchor": "middle", class: "chart-axis-label" },
          coord.point.label,
        ),
      );
    }
  }

  container.appendChild(svg);
  bindChartHover(
    svg,
    readout,
    `Cumulative net spend: ${formatEuro(runningTotal)}`,
    context.tooltipElement,
  );
}

/** Renders the clickable category donut chart and interactive legend list. */
export function renderCategorySection(
  metrics: ComputedMetrics,
  state: ReportState,
  context: ChartContext,
): void {
  const donutWrap = document.getElementById("category-donut");
  const listWrap = document.getElementById("category-list");
  const readout = document.getElementById("category-readout");
  if (!donutWrap || !listWrap || !readout) {
    return;
  }
  donutWrap.innerHTML = "";
  listWrap.innerHTML = "";

  const positives = metrics.categories.filter((entry) => entry.net > 0);
  if (positives.length === 0) {
    donutWrap.appendChild(createHtmlElement("div", { class: "empty-state" }, "No category data"));
    return;
  }

  const totalPositive = positives.reduce((sum, entry) => sum + entry.net, 0);
  const size = 196;
  const radius = 68;
  const center = size / 2;
  const circumference = 2 * Math.PI * radius;
  let offset = 0;
  const svg = createSvgElement("svg", {
    viewBox: `0 0 ${size} ${size}`,
    class: "chart-svg",
    style: "max-width:196px;margin:0 auto",
  });

  for (const category of positives) {
    const fraction = category.net / totalPositive;
    const dash = fraction * circumference;
    const segment = createSvgElement("g", {
      "data-chart-col": "1",
      "data-chart-readout": `${category.name} · ${formatEuro(category.net)} (${category.share.toFixed(1)}%)`,
      "data-tooltip": `${category.name}\n${formatEuro(category.net)} (${category.share.toFixed(1)}%)\n${category.count} items`,
    });
    segment.appendChild(
      createSvgElement("circle", {
        cx: center,
        cy: center,
        r: radius,
        fill: "none",
        stroke: resolveCategoryColor(context.allCategories, category.name),
        "stroke-width": 24,
        "stroke-dasharray": `${dash.toFixed(2)} ${(circumference - dash).toFixed(2)}`,
        "stroke-dashoffset": (-offset).toFixed(2),
        transform: `rotate(-90 ${center} ${center})`,
        class: "chart-bar",
      }),
    );
    segment.addEventListener("click", () => {
      context.onSelectCategory(state.category === category.name ? "" : category.name);
    });
    svg.appendChild(segment);
    offset += dash;
  }

  svg.appendChild(
    createSvgElement(
      "text",
      { x: center, y: center - 3, "text-anchor": "middle", class: "chart-axis-label" },
      "TOTAL",
    ),
  );
  svg.appendChild(
    createSvgElement(
      "text",
      {
        x: center,
        y: center + 14,
        "text-anchor": "middle",
        fill: "hsl(var(--foreground))",
        style: "font-family:var(--font-display);font-size:13px;font-weight:700",
      },
      formatCompactEuro(metrics.net),
    ),
  );

  donutWrap.appendChild(svg);
  bindChartHover(
    svg,
    readout,
    state.category ? `Filtered: ${state.category}` : "Click a category to filter",
    context.tooltipElement,
  );

  for (const category of metrics.categories) {
    const row = createHtmlElement("div", {
      class: `cat-row${state.category === category.name ? " is-selected" : ""}`,
    });
    row.appendChild(
      createHtmlElement("span", {
        class: "legend-swatch",
        style: `background:${resolveCategoryColor(context.allCategories, category.name)}`,
      }),
    );
    row.appendChild(createHtmlElement("span", { class: "cat-name" }, category.name));
    row.appendChild(
      createHtmlElement("span", { class: "tone-muted" }, `${category.share.toFixed(1)}%`),
    );
    row.appendChild(createHtmlElement("span", {}, formatEuro(category.net)));
    row.addEventListener("click", () => {
      context.onSelectCategory(state.category === category.name ? "" : category.name);
    });
    listWrap.appendChild(row);
  }
}

/** Renders the Monday-through-Sunday vertical spending distribution chart. */
export function renderWeekdayChart(metrics: ComputedMetrics, context: ChartContext): void {
  const container = document.getElementById("weekday-chart");
  const readout = document.getElementById("weekday-readout");
  if (!container || !readout) {
    return;
  }
  container.innerHTML = "";

  const weekdaySum = metrics.weekdays.slice(0, 5).reduce((sum, day) => sum + day.net, 0);
  const weekendSum = metrics.weekdays.slice(5).reduce((sum, day) => sum + day.net, 0);
  const weekdayShare = metrics.net !== 0 ? (weekdaySum / metrics.net) * 100 : 0;
  const weekendShare = metrics.net !== 0 ? (weekendSum / metrics.net) * 100 : 0;
  const defaultReadout = `Weekday ${weekdayShare.toFixed(1)}% · Weekend ${weekendShare.toFixed(1)}%`;
  readout.textContent = defaultReadout;

  const maxDay = metrics.weekdays.reduce((highest, day) => Math.max(highest, day.net), 100);
  const width = 520;
  const height = 210;
  const padLeft = 52;
  const padRight = 14;
  const padTop = 16;
  const padBottom = 30;
  const plotWidth = width - padLeft - padRight;
  const plotHeight = height - padTop - padBottom;
  const svg = createSvgElement("svg", { viewBox: `0 0 ${width} ${height}`, class: "chart-svg" });

  for (let step = 0; step <= 4; step += 1) {
    const value = (maxDay / 4) * step;
    const yPos = padTop + plotHeight - (value / maxDay) * plotHeight;
    svg.appendChild(
      createSvgElement("line", {
        x1: padLeft,
        y1: yPos,
        x2: width - padRight,
        y2: yPos,
        class: "chart-grid-line",
      }),
    );
    svg.appendChild(
      createSvgElement(
        "text",
        { x: padLeft - 6, y: yPos + 3, "text-anchor": "end", class: "chart-axis-label" },
        formatCompactEuro(value),
      ),
    );
  }

  const colWidth = plotWidth / 7;
  const barWidth = colWidth * 0.56;
  for (let i = 0; i < metrics.weekdays.length; i += 1) {
    const day = metrics.weekdays[i];
    if (!day) {
      continue;
    }
    const centerX = padLeft + i * colWidth + colWidth / 2;
    const barHeight = (Math.max(0, day.net) / maxDay) * plotHeight;
    const share = metrics.net !== 0 ? (day.net / metrics.net) * 100 : 0;
    const isWeekend = i >= 5;

    const column = createSvgElement("g", {
      "data-chart-col": "1",
      "data-chart-readout": `${day.name} · ${formatEuro(day.net)} (${share.toFixed(1)}%, ${day.count}x)`,
      "data-tooltip": `${day.name}\n${formatEuro(day.net)} (${share.toFixed(1)}%)\n${day.count} transactions`,
    });
    column.appendChild(
      createSvgElement("rect", {
        x: centerX - barWidth / 2,
        y: padTop + plotHeight - barHeight,
        width: barWidth,
        height: Math.max(0, barHeight),
        rx: 2,
        fill: isWeekend ? "hsl(var(--purple))" : "hsl(var(--accent))",
        class: "chart-bar",
      }),
    );
    column.appendChild(
      createSvgElement("rect", {
        x: padLeft + i * colWidth,
        y: padTop,
        width: colWidth,
        height: plotHeight,
        class: "chart-hit",
      }),
    );
    svg.appendChild(column);
    svg.appendChild(
      createSvgElement(
        "text",
        { x: centerX, y: height - 10, "text-anchor": "middle", class: "chart-axis-label" },
        day.name,
      ),
    );
  }

  container.appendChild(svg);
  bindChartHover(svg, readout, defaultReadout, context.tooltipElement);
}

/** Renders the clickable top-merchants horizontal bar chart by spend or frequency. */
export function renderTopMerchantsChart(
  metrics: ComputedMetrics,
  state: ReportState,
  context: ChartContext,
): void {
  const container = document.getElementById("merchant-chart");
  const readout = document.getElementById("merchant-readout");
  const btnSpend = document.getElementById("btn-merchants-spend");
  const btnFreq = document.getElementById("btn-merchants-freq");
  if (!container || !readout || !btnSpend || !btnFreq) {
    return;
  }

  btnSpend.classList.toggle("is-active", state.merchantMode === "spend");
  btnFreq.classList.toggle("is-active", state.merchantMode === "freq");
  container.innerHTML = "";

  const list = (
    state.merchantMode === "freq" ? metrics.merchantsByFreq : metrics.merchantsBySpend
  ).slice(0, 15);
  if (list.length === 0) {
    container.appendChild(
      createHtmlElement("div", { class: "empty-state" }, "No merchants match the current filter."),
    );
    return;
  }

  const rowHeight = 24;
  const width = 960;
  const height = list.length * rowHeight + 12;
  const labelWidth = 240;
  const valueWidth = 135;
  const barArea = width - labelWidth - valueWidth - 16;
  const maxMetric = list.reduce(
    (highest, merchant) =>
      Math.max(highest, state.merchantMode === "freq" ? merchant.count : merchant.net),
    1,
  );

  const svg = createSvgElement("svg", { viewBox: `0 0 ${width} ${height}`, class: "chart-svg" });
  for (let i = 0; i < list.length; i += 1) {
    const merchant = list[i];
    if (!merchant) {
      continue;
    }
    const rowY = i * rowHeight + 6;
    const metricVal = state.merchantMode === "freq" ? merchant.count : Math.max(0, merchant.net);
    const barWidth = Math.max(2, (metricVal / maxMetric) * barArea);
    const label = merchant.name.length > 30 ? `${merchant.name.slice(0, 29)}…` : merchant.name;

    const row = createSvgElement("g", {
      "data-chart-col": "1",
      "data-chart-readout": `${merchant.name} · ${formatEuro(merchant.net)} (${merchant.count}x, avg ${formatEuro(merchant.avg)})`,
      "data-tooltip": `${merchant.name} [${merchant.category}]\nTotal: ${formatEuro(merchant.net)} (${merchant.share.toFixed(1)}%)\nCount: ${merchant.count} · Avg: ${formatEuro(merchant.avg)}`,
    });
    row.addEventListener("click", () => {
      context.onSelectMerchant(state.search === merchant.name ? "" : merchant.name);
    });
    row.appendChild(
      createSvgElement("rect", { x: 0, y: rowY - 2, width, height: rowHeight, class: "chart-hit" }),
    );
    row.appendChild(
      createSvgElement(
        "text",
        { x: 4, y: rowY + 13, class: "chart-axis-label", fill: "hsl(var(--foreground))" },
        label,
      ),
    );
    row.appendChild(
      createSvgElement("rect", {
        x: labelWidth,
        y: rowY + 3,
        width: barWidth,
        height: 13,
        rx: 2,
        fill: resolveCategoryColor(context.allCategories, merchant.category),
        class: "chart-bar",
      }),
    );
    const rightText =
      state.merchantMode === "freq"
        ? `${merchant.count}x · ${formatEuro(merchant.net)}`
        : `${formatEuro(merchant.net)} (${merchant.share.toFixed(1)}%)`;
    row.appendChild(
      createSvgElement(
        "text",
        { x: width - 4, y: rowY + 13, "text-anchor": "end", class: "chart-axis-label" },
        rightText,
      ),
    );
    svg.appendChild(row);
  }

  container.appendChild(svg);
  bindChartHover(
    svg,
    readout,
    "Click any merchant bar to filter transactions",
    context.tooltipElement,
  );
}

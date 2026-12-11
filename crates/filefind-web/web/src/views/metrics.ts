/**
 * Filetypes & Metrics view controller: top extensions chart, category donut,
 * file size & age histograms, largest files, duplicate candidates, and bytes/count toggles.
 */

import { formatBytes, seriesColorAt } from "@cli-tools/web-theme";

import { apiGet, buildQueryString, escapeHtml, formatCount, formatShareBps, revealPath } from "../api";
import { extractParentPath } from "./search";
import type { AppNavigator, DistributionsMetricsResponse, FiletypesMetricsResponse, VolumeOverviewRow } from "../types";

export class MetricsController {
  private readonly nav: AppNavigator;
  private selectedVolumeId: number | null = null;
  private metricMode: "bytes" | "count" = "bytes";

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindControls();
  }

  /** Synchronizes the volume selector dropdown options. */
  updateVolumes(volumes: VolumeOverviewRow[]): void {
    const select = document.getElementById("metrics-volume") as HTMLSelectElement | null;
    if (!select) {
      return;
    }
    const previous = select.value;
    select.innerHTML = `<option value="">All volumes</option>${volumes
      .map((vol) => {
        const label = vol.label ? `${vol.mount_point} (${vol.label})` : vol.mount_point;
        return `<option value="${vol.id}">${escapeHtml(label)}</option>`;
      })
      .join("")}`;
    select.value = previous;
  }

  /** Fetches both `/api/metrics/filetypes` and `/api/metrics/distributions` in parallel. */
  async refresh(): Promise<void> {
    const query = buildQueryString({
      volume_id: this.selectedVolumeId,
      metric: this.metricMode,
    });

    const [filetypes, distributions] = await Promise.all([
      apiGet<FiletypesMetricsResponse>(`/api/metrics/filetypes${query}`),
      apiGet<DistributionsMetricsResponse>(`/api/metrics/distributions${query}`),
    ]);

    this.renderFiletypes(filetypes);
    this.renderDistributions(distributions);
  }

  private renderFiletypes(data: FiletypesMetricsResponse): void {
    const scopeSummary = document.getElementById("metrics-scope-summary");
    if (scopeSummary) {
      scopeSummary.textContent = `${formatCount(data.total_files)} files · ${formatBytes(data.total_bytes)} · gen #${formatCount(data.generation)}`;
    }

    const extChart = document.getElementById("metrics-extensions-chart");
    if (extChart) {
      extChart.innerHTML = data.extensions_chart_svg;
      this.nav.rebindCharts(extChart);
    }

    const catDonut = document.getElementById("metrics-category-donut");
    if (catDonut) {
      catDonut.innerHTML = data.category_donut_svg;
      this.nav.rebindCharts(catDonut);
    }

    const catBody = document.querySelector<HTMLTableSectionElement>("#metrics-categories-table tbody");
    if (catBody) {
      if (data.categories.length === 0) {
        catBody.innerHTML = `<tr><td colspan="4" class="empty-state">No categories available.</td></tr>`;
      } else {
        // The donut skips empty categories, so only those advance the series color index.
        let colorIndex = 0;
        catBody.innerHTML = data.categories
          .map((cat) => {
            const color = cat.total_bytes > 0 ? seriesColorAt(colorIndex++) : "hsl(var(--border))";
            return `
            <tr>
              <td>
                <div class="name-cell">
                  <span class="legend-swatch" style="background:${color}"></span>
                  <button type="button" class="link-btn" data-action="filter-category" data-category="${escapeHtml(cat.category)}">${escapeHtml(cat.label)}</button>
                </div>
              </td>
              <td class="num">${escapeHtml(formatCount(cat.file_count))}</td>
              <td class="num">${escapeHtml(formatBytes(cat.total_bytes))}</td>
              <td class="num">${formatShareBps(cat.share_bps)}</td>
            </tr>
          `;
          })
          .join("");
      }
    }
  }

  private renderDistributions(data: DistributionsMetricsResponse): void {
    const sizeChart = document.getElementById("metrics-size-chart");
    if (sizeChart) {
      sizeChart.innerHTML = data.size_histogram_svg;
      this.nav.rebindCharts(sizeChart);
    }

    const ageChart = document.getElementById("metrics-age-chart");
    if (ageChart) {
      ageChart.innerHTML = data.age_histogram_svg;
      this.nav.rebindCharts(ageChart);
    }

    const largestBody = document.querySelector<HTMLTableSectionElement>("#metrics-largest-files-table tbody");
    if (largestBody) {
      if (data.largest_files.length === 0) {
        largestBody.innerHTML = `<tr><td colspan="3" class="empty-state">No indexed files.</td></tr>`;
      } else {
        largestBody.innerHTML = data.largest_files
          .map((file) => {
            const name = escapeHtml(file.name);
            const displayPath = escapeHtml(file.display_path);
            return `
            <tr>
              <td>
                <div class="cell-stack">
                  <button type="button" class="link-btn truncate truncate-narrow" data-action="search-file" data-name="${name}" title="${name}">${name}</button>
                  <span class="cell-sub mono truncate truncate-narrow" title="${displayPath}">${escapeHtml(extractParentPath(file.display_path))}</span>
                </div>
              </td>
              <td class="num">${escapeHtml(formatBytes(file.size))}</td>
              <td><button type="button" class="btn btn-sm btn-ghost" data-action="reveal-file" data-path="${escapeHtml(file.full_path)}">Reveal</button></td>
            </tr>
          `;
          })
          .join("");
      }
    }

    const dupesSummary = document.getElementById("metrics-dupes-summary");
    if (dupesSummary) {
      dupesSummary.textContent = `${formatCount(data.duplicates.group_count)} groups · ${formatBytes(data.duplicates.reclaimable_bytes)} reclaimable`;
    }

    const dupesBody = document.querySelector<HTMLTableSectionElement>("#metrics-duplicates-table tbody");
    if (dupesBody) {
      if (data.duplicates.top_groups.length === 0) {
        dupesBody.innerHTML = `<tr><td colspan="4" class="empty-state">No duplicate filename stems detected.</td></tr>`;
      } else {
        dupesBody.innerHTML = data.duplicates.top_groups
          .map(
            (group) => `
            <tr>
              <td><button type="button" class="link-btn truncate truncate-narrow" data-action="search-dupe" data-stem="${escapeHtml(group.stem)}" title="${escapeHtml(group.stem)}">${escapeHtml(group.stem)}</button></td>
              <td class="num">${escapeHtml(formatCount(group.file_count))}</td>
              <td class="num">${escapeHtml(formatBytes(group.reclaimable_bytes))}</td>
              <td><button type="button" class="btn btn-sm btn-ghost" data-action="search-dupe" data-stem="${escapeHtml(group.stem)}">Search</button></td>
            </tr>
          `,
          )
          .join("");
      }
    }
  }

  private bindControls(): void {
    const view = document.getElementById("view-metrics");
    if (!view) {
      return;
    }

    const volumeSelect = document.getElementById("metrics-volume") as HTMLSelectElement | null;
    volumeSelect?.addEventListener("change", () => {
      const value = volumeSelect.value;
      this.selectedVolumeId = value.length > 0 ? Number.parseInt(value, 10) : null;
      void this.refresh();
    });

    const toggleGroup = document.getElementById("metrics-metric-toggle");
    toggleGroup?.addEventListener("click", (event) => {
      const button = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>("button[data-metric]");
      if (!button) {
        return;
      }
      const mode = button.dataset["metric"];
      if (mode !== "bytes" && mode !== "count") {
        return;
      }
      this.metricMode = mode;
      for (const candidate of toggleGroup.querySelectorAll<HTMLButtonElement>("button[data-metric]")) {
        candidate.classList.toggle("is-active", candidate.dataset["metric"] === mode);
      }
      void this.refresh();
    });

    view.addEventListener("click", (event) => {
      const target = (event.target as HTMLElement | null)?.closest<HTMLElement>("[data-action]");
      if (target) {
        const action = target.dataset["action"];
        if (action === "filter-category") {
          this.nav.navigateToSearch({
            category: target.dataset["category"] ?? "",
            volumeId: this.selectedVolumeId === null ? "" : String(this.selectedVolumeId),
          });
          return;
        }
        if (action === "search-file") {
          this.nav.navigateToSearch({
            query: target.dataset["name"] ?? "",
            mode: "exact",
          });
          return;
        }
        if (action === "search-dupe") {
          this.nav.navigateToSearch({
            query: target.dataset["stem"] ?? "",
          });
          return;
        }
        if (action === "reveal-file") {
          const path = target.dataset["path"] ?? "";
          if (path.length > 0) {
            void revealPath(this.nav.config.csrfToken, path)
              .then((response) => this.nav.notify(response.message || "Revealed in file manager.", "positive"))
              .catch((error) => this.nav.notify(error instanceof Error ? error.message : String(error), "danger"));
          }
          return;
        }
      }

      // Clicking a chart bar/slice drills down into Search.
      const extensionTarget = (event.target as Element | null)?.closest<SVGElement>("[data-extension]");
      if (extensionTarget && extensionTarget.closest("#metrics-extensions-chart") !== null) {
        const extension = extensionTarget.dataset["extension"] ?? "";
        if (extension.length > 0) {
          this.nav.navigateToSearch({
            extensions: extension === "(none)" ? "" : extension,
            volumeId: this.selectedVolumeId === null ? "" : String(this.selectedVolumeId),
          });
        }
        return;
      }

      const categoryTarget = (event.target as Element | null)?.closest<SVGElement>("[data-category]");
      if (categoryTarget && categoryTarget.closest("#metrics-category-donut") !== null) {
        const category = categoryTarget.dataset["category"] ?? "";
        if (category.length > 0) {
          this.nav.navigateToSearch({
            category,
            volumeId: this.selectedVolumeId === null ? "" : String(this.selectedVolumeId),
          });
        }
      }
    });
  }
}

export { formatShareBps };

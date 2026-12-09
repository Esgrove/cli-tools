/**
 * Filetypes & Metrics view controller: top extensions chart, category donut,
 * file size & age histograms, largest files, duplicate candidates, and bytes/count toggles.
 */

import { formatBytes } from "@cli-tools/web-theme";

import { apiGet, buildQueryString, escapeHtml, formatCount, formatShareBps } from "../api";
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
    const select = document.getElementById("metrics-volume-select") as HTMLSelectElement | null;
    if (!select) {
      return;
    }
    const previous = select.value;
    select.innerHTML = `<option value="">All Volumes</option>${volumes
      .map((vol) => {
        const label = vol.label ? `${vol.mount_point} (${vol.label})` : vol.mount_point;
        return `<option value="${vol.id}">${escapeHtml(label)}</option>`;
      })
      .join("")}`;
    select.value = previous;
  }

  /** Fetches both `/api/metrics/filetypes` and `/api/metrics/distributions` in parallel. */
  async refresh(): Promise<void> {
    const byCount = this.metricMode === "count";
    const byBytes = this.metricMode === "bytes";
    const filetypesQuery = buildQueryString({
      volume_id: this.selectedVolumeId,
      by_count: byCount ? "true" : "false",
      limit: 20,
    });
    const distQuery = buildQueryString({
      volume_id: this.selectedVolumeId,
      by_bytes: byBytes ? "true" : "false",
      limit: 30,
    });

    const [filetypes, distributions] = await Promise.all([
      apiGet<FiletypesMetricsResponse>(`/api/metrics/filetypes${filetypesQuery}`),
      apiGet<DistributionsMetricsResponse>(`/api/metrics/distributions${distQuery}`),
    ]);

    this.renderFiletypes(filetypes);
    this.renderDistributions(distributions);
  }

  private renderFiletypes(data: FiletypesMetricsResponse): void {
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

    const catLegend = document.getElementById("metrics-category-legend");
    if (catLegend) {
      catLegend.innerHTML = data.categories
        .map(
          (cat) => `
          <button type="button" class="legend-item" data-action="filter-category" data-category="${escapeHtml(cat.category)}">
            <span class="name">${escapeHtml(cat.label)}</span>
            <span class="val">${escapeHtml(formatBytes(cat.total_bytes))} · ${escapeHtml(formatCount(cat.file_count))} files</span>
          </button>
        `,
        )
        .join("");
    }
  }

  private renderDistributions(data: DistributionsMetricsResponse): void {
    const sizeChart = document.getElementById("metrics-size-histogram");
    if (sizeChart) {
      sizeChart.innerHTML = data.size_histogram_svg;
      this.nav.rebindCharts(sizeChart);
    }

    const ageChart = document.getElementById("metrics-age-histogram");
    if (ageChart) {
      ageChart.innerHTML = data.age_histogram_svg;
      this.nav.rebindCharts(ageChart);
    }

    const largestBody = document.getElementById("metrics-largest-files-body");
    if (largestBody) {
      if (data.largest_files.length === 0) {
        largestBody.innerHTML = `<tr><td colspan="3" class="empty-state">No indexed files.</td></tr>`;
      } else {
        largestBody.innerHTML = data.largest_files
          .map(
            (file) => `
            <tr>
              <td><button type="button" class="link-btn" data-action="search-file" data-name="${escapeHtml(file.name)}">${escapeHtml(file.name)}</button></td>
              <td class="path-cell" title="${escapeHtml(file.display_path)}">${escapeHtml(file.display_path)}</td>
              <td class="num">${escapeHtml(formatBytes(file.size))}</td>
            </tr>
          `,
          )
          .join("");
      }
    }

    const dupesSummary = document.getElementById("metrics-dupes-summary");
    if (dupesSummary) {
      dupesSummary.textContent = `${formatCount(data.duplicates.group_count)} groups · ${formatBytes(data.duplicates.reclaimable_bytes)} reclaimable`;
    }

    const dupesBody = document.getElementById("metrics-dupes-body");
    if (dupesBody) {
      if (data.duplicates.top_groups.length === 0) {
        dupesBody.innerHTML = `<tr><td colspan="4" class="empty-state">No duplicate filename stems detected.</td></tr>`;
      } else {
        dupesBody.innerHTML = data.duplicates.top_groups
          .map(
            (group) => `
            <tr>
              <td><button type="button" class="link-btn mono" data-action="search-dupe" data-stem="${escapeHtml(group.stem)}">${escapeHtml(group.stem)}</button></td>
              <td class="num">${escapeHtml(formatCount(group.file_count))}</td>
              <td class="num">${escapeHtml(formatBytes(group.total_bytes))}</td>
              <td class="num">${escapeHtml(formatBytes(group.reclaimable_bytes))}</td>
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

    const volumeSelect = document.getElementById("metrics-volume-select") as HTMLSelectElement | null;
    volumeSelect?.addEventListener("change", () => {
      const value = volumeSelect.value;
      this.selectedVolumeId = value.length > 0 ? Number.parseInt(value, 10) : null;
      void this.refresh();
    });

    const toggleGroup = document.getElementById("metrics-mode-toggle");
    toggleGroup?.addEventListener("click", (event) => {
      const button = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>("button[data-mode]");
      if (!button) {
        return;
      }
      const mode = button.dataset["mode"];
      if (mode !== "bytes" && mode !== "count") {
        return;
      }
      this.metricMode = mode;
      for (const candidate of toggleGroup.querySelectorAll<HTMLButtonElement>("button[data-mode]")) {
        candidate.classList.toggle("active", candidate.dataset["mode"] === mode);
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
      }

      // Clicking a chart bar/slice with a `data-key` drills down into Search.
      const chartTarget = (event.target as HTMLElement | null)?.closest<SVGElement>("[data-key]");
      if (chartTarget) {
        const key = chartTarget.dataset["key"] ?? "";
        if (key.length === 0) {
          return;
        }
        const inExtensions = chartTarget.closest("#metrics-extensions-chart") !== null;
        const inCategory = chartTarget.closest("#metrics-category-donut") !== null;
        if (inExtensions) {
          this.nav.navigateToSearch({
            extensions: key === "(none)" ? "" : key,
            volumeId: this.selectedVolumeId === null ? "" : String(this.selectedVolumeId),
          });
        } else if (inCategory) {
          this.nav.navigateToSearch({
            category: key,
            volumeId: this.selectedVolumeId === null ? "" : String(this.selectedVolumeId),
          });
        }
      }
    });
  }
}

export { formatShareBps };

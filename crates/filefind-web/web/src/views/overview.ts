/**
 * Overview view controller: KPI tiles, the volumes table with share bars, the category donut and list,
 * daemon health and controls, and the top directories.
 */

import { formatBytes, seriesColorAt } from "@cli-tools/web-theme";

import { apiGet, apiPost, escapeHtml, formatCount, formatShareBps, formatUptime } from "../api";
import { entryIcon, shareBar } from "../markup";
import type { AppNavigator, DaemonStatusSnapshot, OverviewResponse, VolumeOverviewRow } from "../types";

/** One KPI tile of the overview header strip. */
interface KpiTile {
  label: string;
  value: string;
  sub: string;
  tone?: string | undefined;
}

export class OverviewController {
  private readonly nav: AppNavigator;
  private latestGeneration = -1;

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindStaticControls();
  }

  /** Fetches and renders the overview snapshot. */
  async refresh(force = false): Promise<OverviewResponse | null> {
    const data = await apiGet<OverviewResponse>("/api/overview");
    if (!force && data.generation === this.latestGeneration) {
      this.renderStatus(data.status);
      return data;
    }
    this.latestGeneration = data.generation;
    this.nav.updateVolumesList(data.volumes);
    this.render(data);
    return data;
  }

  /** Updates the daemon health card and control states from a status snapshot. */
  renderStatus(status: DaemonStatusSnapshot): void {
    for (const buttonId of ["btn-health-rescan", "btn-health-prune"]) {
      const button = document.getElementById(buttonId);
      button?.toggleAttribute("disabled", !status.daemon_connected);
    }

    const sourceLabel =
      status.source === "embedded_daemon"
        ? "Embedded Daemon"
        : status.source === "daemon_ipc"
          ? "Daemon IPC"
          : "Offline redb Snapshot";

    const badge = document.getElementById("health-source-badge");
    if (badge) {
      badge.textContent = sourceLabel;
    }

    const healthGrid = document.getElementById("overview-health-grid");
    if (healthGrid) {
      const stateText = status.is_paused ? `${status.state} (paused)` : status.state;
      const rows: Array<[string, string]> = [
        ["State", stateText],
        ["Uptime", formatUptime(status.uptime_seconds)],
        ["Pending changes", formatCount(status.pending_changes)],
        ["Index generation", `#${formatCount(status.index_generation)}`],
        ["Monitored volumes", formatCount(status.monitored_volumes)],
        ["Database size", formatBytes(status.database_bytes)],
      ];
      healthGrid.innerHTML = rows
        .map(
          ([label, value]) =>
            `<div class="health-row"><dt>${escapeHtml(label)}</dt><dd>${escapeHtml(value)}</dd></div>`,
        )
        .join("");
    }
  }

  private render(data: OverviewResponse): void {
    this.renderStatus(data.status);
    this.renderKpis(data);
    this.renderVolumes(data.volumes);
    this.renderCategories(data);
    this.renderTopDirectories(data);
  }

  private renderKpis(data: OverviewResponse): void {
    const kpiContainer = document.getElementById("overview-kpis");
    if (!kpiContainer) {
      return;
    }
    const onlineVolumes = data.volumes.filter((volume) => volume.is_online).length;
    const allOnline = onlineVolumes === data.volumes.length;
    const tiles: KpiTile[] = [
      {
        label: "Indexed Files",
        value: formatCount(data.total_files),
        sub: `${formatCount(data.total_directories)} directories`,
      },
      {
        label: "Total Size",
        value: formatBytes(data.total_bytes),
        sub: `across ${formatCount(data.volumes.length)} volumes`,
      },
      {
        label: "Online Volumes",
        value: `${onlineVolumes} / ${data.volumes.length}`,
        sub: `index generation #${formatCount(data.generation)}`,
        tone: allOnline ? "tone-positive" : "tone-warning",
      },
      {
        label: "Reclaimable Duplicates",
        value: formatBytes(data.duplicates.reclaimable_bytes),
        sub: `${formatCount(data.duplicates.group_count)} duplicate groups`,
        tone: data.duplicates.reclaimable_bytes > 0 ? "tone-highlight" : undefined,
      },
    ];
    kpiContainer.innerHTML = tiles
      .map(
        (tile) => `
        <div class="kpi-tile">
          <div class="kpi-label">${escapeHtml(tile.label)}</div>
          <div class="kpi-value ${tile.tone ?? ""}">${escapeHtml(tile.value)}</div>
          <div class="kpi-sub">${escapeHtml(tile.sub)}</div>
        </div>
      `,
      )
      .join("");
  }

  private renderVolumes(volumes: VolumeOverviewRow[]): void {
    const volumesBody = document.querySelector<HTMLTableSectionElement>("#overview-volumes-table tbody");
    if (!volumesBody) {
      return;
    }
    if (volumes.length === 0) {
      volumesBody.innerHTML = `<tr><td colspan="8" class="empty-state">No volumes indexed yet.</td></tr>`;
      return;
    }
    volumesBody.innerHTML = volumes
      .map((volume, index) => {
        const mount = escapeHtml(volume.mount_point);
        const label = volume.label && volume.label !== volume.mount_point ? volume.label : null;
        const statusClass = volume.is_online ? "badge-online" : "badge-offline";
        const statusText = volume.is_online ? "Online" : "Offline";
        const labelMarkup = label ? `<span class="muted">${escapeHtml(label)}</span>` : "";
        return `
          <tr data-volume-id="${volume.id}" data-mount="${mount}">
            <td>
              <div class="name-cell">
                <button type="button" class="link-btn is-strong truncate truncate-narrow" data-action="explore-volume" data-path="${mount}" data-volume="${volume.id}" title="${mount}">${mount}</button>
                ${labelMarkup}
              </div>
            </td>
            <td><span class="badge-pill">${escapeHtml(volume.volume_type)}</span></td>
            <td><span class="badge-pill ${statusClass}">${statusText}</span></td>
            <td class="num">${escapeHtml(formatCount(volume.file_count))}</td>
            <td class="num">${escapeHtml(formatCount(volume.directory_count))}</td>
            <td class="num">${escapeHtml(formatBytes(volume.total_size))}</td>
            <td>${shareBar(volume.share_bps, seriesColorAt(index))}</td>
            <td><button type="button" class="btn btn-sm btn-ghost" data-action="explore-volume" data-path="${mount}" data-volume="${volume.id}">Browse</button></td>
          </tr>
        `;
      })
      .join("");
  }

  private renderCategories(data: OverviewResponse): void {
    const categoryChart = document.getElementById("overview-category-chart");
    if (categoryChart) {
      categoryChart.innerHTML = data.category_donut_svg;
      this.nav.rebindCharts(categoryChart);
    }

    const categoryLegend = document.getElementById("overview-category-legend");
    if (!categoryLegend) {
      return;
    }
    // The donut skips empty categories, so only those advance the series color index.
    let colorIndex = 0;
    categoryLegend.innerHTML = data.categories
      .map((category) => {
        const color = category.total_bytes > 0 ? seriesColorAt(colorIndex++) : "hsl(var(--border))";
        return `
          <button type="button" class="category-row" data-action="search-category" data-category="${escapeHtml(category.category)}" title="${escapeHtml(formatCount(category.file_count))} files">
            <span class="legend-swatch" style="background:${color}"></span>
            <span>${escapeHtml(category.label)}</span>
            <span class="category-value">${escapeHtml(formatBytes(category.total_bytes))}</span>
            <span class="category-share">${formatShareBps(category.share_bps)}</span>
          </button>
        `;
      })
      .join("");
  }

  private renderTopDirectories(data: OverviewResponse): void {
    const topDirsBody = document.querySelector<HTMLTableSectionElement>("#overview-top-dirs-table tbody");
    if (!topDirsBody) {
      return;
    }
    if (data.top_directories.length === 0) {
      topDirsBody.innerHTML = `<tr><td colspan="4" class="empty-state">No directories indexed.</td></tr>`;
      return;
    }
    topDirsBody.innerHTML = data.top_directories
      .map((directory) => {
        const displayPath = escapeHtml(directory.display_path);
        return `
          <tr>
            <td>
              <div class="name-cell">
                ${entryIcon(true)}
                <button type="button" class="link-btn mono truncate" data-action="explore-dir" data-path="${escapeHtml(directory.full_path)}" data-volume="${directory.volume_id}" title="${displayPath}">${displayPath}</button>
              </div>
            </td>
            <td class="num">${escapeHtml(formatCount(directory.file_count))}</td>
            <td class="num">${escapeHtml(formatBytes(directory.size))}</td>
            <td>${shareBar(directory.share_bps)}</td>
          </tr>
        `;
      })
      .join("");
  }

  private bindStaticControls(): void {
    const view = document.getElementById("view-overview");
    if (!view) {
      return;
    }

    view.addEventListener("click", (event) => {
      const target = (event.target as HTMLElement | null)?.closest<HTMLElement>("[data-action]");
      if (target) {
        const action = target.dataset["action"];
        if (action === "explore-volume" || action === "explore-dir") {
          const path = target.dataset["path"] ?? "";
          const volumeId = target.dataset["volume"] ? Number.parseInt(target.dataset["volume"], 10) : null;
          this.nav.navigateToExplorer(path, Number.isFinite(volumeId) ? volumeId : null);
        } else if (action === "search-category") {
          const category = target.dataset["category"] ?? "";
          if (category.length > 0) {
            this.nav.navigateToSearch({ category });
          }
        }
        return;
      }

      const categoryTarget = (event.target as Element | null)?.closest<SVGElement>("[data-category]");
      if (categoryTarget && categoryTarget.closest("#overview-category-chart") !== null) {
        const category = categoryTarget.dataset["category"] ?? "";
        if (category.length > 0) {
          this.nav.navigateToSearch({ category });
        }
      }
    });

    this.bindDaemonButton("btn-health-rescan", () => "/api/daemon/rescan");
    this.bindDaemonButton("btn-health-prune", () => "/api/daemon/prune");
    this.bindDaemonButton("btn-health-refresh", () => "/api/index/refresh");
  }

  private bindDaemonButton(buttonId: string, endpointResolver: () => string): void {
    const button = document.getElementById(buttonId);
    if (!button) {
      return;
    }
    button.addEventListener("click", () => {
      void this.triggerDaemonAction(button as HTMLButtonElement, endpointResolver());
    });
  }

  private async triggerDaemonAction(button: HTMLButtonElement, endpoint: string): Promise<void> {
    button.disabled = true;
    try {
      const response = await apiPost<{ ok: boolean; message: string }>(endpoint, this.nav.config.csrfToken);
      this.nav.notify(response.message || "Action completed.", "positive");
      await this.refresh(true);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      this.nav.notify(message, "danger");
    } finally {
      button.disabled = false;
    }
  }
}

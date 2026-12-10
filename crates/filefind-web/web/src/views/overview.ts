/**
 * Overview view controller: KPI tiles, volumes table & bar chart, category donut,
 * daemon health & controls, and top directories.
 */

import { formatBytes } from "@cli-tools/web-theme";

import { apiGet, apiPost, escapeHtml, formatCount, formatShareBps, formatUptime } from "../api";
import type { AppNavigator, DaemonStatusSnapshot, OverviewResponse, VolumeOverviewRow } from "../types";

export class OverviewController {
  private readonly nav: AppNavigator;
  private latestGeneration = -1;
  private volumes: VolumeOverviewRow[] = [];

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindStaticControls();
  }

  /** Fetches and renders the overview snapshot. */
  async refresh(force = false): Promise<OverviewResponse | null> {
    const data = await apiGet<OverviewResponse>("/api/overview");
    this.volumes = data.volumes;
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
      healthGrid.innerHTML = `
        <div class="health-cell"><dt>Source</dt><dd>${escapeHtml(sourceLabel)}</dd></div>
        <div class="health-cell"><dt>State</dt><dd>${escapeHtml(stateText)}</dd></div>
        <div class="health-cell"><dt>Uptime</dt><dd>${escapeHtml(formatUptime(status.uptime_seconds))}</dd></div>
        <div class="health-cell"><dt>Pending Queue</dt><dd>${escapeHtml(formatCount(status.pending_changes))}</dd></div>
        <div class="health-cell"><dt>Index Gen</dt><dd>#${escapeHtml(formatCount(status.index_generation))}</dd></div>
        <div class="health-cell"><dt>DB Size</dt><dd>${escapeHtml(formatBytes(status.database_bytes))}</dd></div>
      `;
    }
  }

  private render(data: OverviewResponse): void {
    this.renderStatus(data.status);

    const kpiContainer = document.getElementById("overview-kpis");
    if (kpiContainer) {
      const onlineVolumes = data.volumes.filter((volume) => volume.is_online).length;
      kpiContainer.innerHTML = `
        <div class="kpi">
          <div class="kpi-label">Indexed Files</div>
          <div class="kpi-value">${escapeHtml(formatCount(data.total_files))}</div>
          <div class="kpi-sub">${escapeHtml(formatCount(data.total_directories))} directories</div>
        </div>
        <div class="kpi">
          <div class="kpi-label">Total Indexed Size</div>
          <div class="kpi-value">${escapeHtml(formatBytes(data.total_bytes))}</div>
          <div class="kpi-sub">across ${escapeHtml(formatCount(data.volumes.length))} volumes</div>
        </div>
        <div class="kpi">
          <div class="kpi-label">Online Volumes</div>
          <div class="kpi-value ${onlineVolumes === data.volumes.length ? "positive" : ""}">${onlineVolumes} / ${data.volumes.length}</div>
          <div class="kpi-sub">generation #${escapeHtml(formatCount(data.generation))}</div>
        </div>
        <div class="kpi">
          <div class="kpi-label">Reclaimable Duplicates</div>
          <div class="kpi-value ${data.duplicates.reclaimable_bytes > 0 ? "accent" : ""}">${escapeHtml(formatBytes(data.duplicates.reclaimable_bytes))}</div>
          <div class="kpi-sub">${escapeHtml(formatCount(data.duplicates.group_count))} duplicate groups</div>
        </div>
      `;
    }

    const volumeChart = document.getElementById("overview-volume-chart");
    if (volumeChart) {
      volumeChart.innerHTML = data.volume_chart_svg;
      this.nav.rebindCharts(volumeChart);
    }

    const volumesBody = document.querySelector<HTMLTableSectionElement>("#overview-volumes-table tbody");
    if (volumesBody) {
      if (data.volumes.length === 0) {
        volumesBody.innerHTML = `<tr><td colspan="8" class="empty-state">No volumes indexed yet.</td></tr>`;
      } else {
        volumesBody.innerHTML = data.volumes
          .map((volume) => {
            const label = volume.label ?? volume.mount_point;
            const statusClass = volume.is_online ? "badge-online" : "badge-offline";
            const statusText = volume.is_online ? "Online" : "Offline";
            return `
              <tr data-volume-id="${volume.id}" data-mount="${escapeHtml(volume.mount_point)}">
                <td><button type="button" class="link-btn" data-action="explore-volume" data-path="${escapeHtml(volume.mount_point)}" data-volume="${volume.id}">${escapeHtml(label)}</button></td>
                <td class="mono">${escapeHtml(volume.mount_point)}</td>
                <td><span class="badge-pill">${escapeHtml(volume.volume_type)}</span></td>
                <td><span class="badge-pill ${statusClass}">${statusText}</span></td>
                <td class="num">${escapeHtml(formatCount(volume.file_count))}</td>
                <td class="num">${escapeHtml(formatCount(volume.directory_count))}</td>
                <td class="num">${escapeHtml(formatBytes(volume.total_size))} <span class="muted">(${formatShareBps(volume.share_bps)})</span></td>
                <td><button type="button" class="btn btn-sm" data-action="explore-volume" data-path="${escapeHtml(volume.mount_point)}" data-volume="${volume.id}">Browse</button></td>
              </tr>
            `;
          })
          .join("");
      }
    }

    const categoryChart = document.getElementById("overview-category-chart");
    if (categoryChart) {
      categoryChart.innerHTML = data.category_donut_svg;
      this.nav.rebindCharts(categoryChart);
    }

    const categoryLegend = document.getElementById("overview-category-legend");
    if (categoryLegend) {
      categoryLegend.innerHTML = data.categories
        .map(
          (cat) => `
          <button type="button" class="legend-item" data-action="search-category" data-category="${escapeHtml(cat.category)}">
            <span class="name">${escapeHtml(cat.label)}</span>
            <span class="val">${escapeHtml(formatBytes(cat.total_bytes))} · ${formatShareBps(cat.share_bps)}</span>
          </button>
        `,
        )
        .join("");
    }

    const topDirsBody = document.querySelector<HTMLTableSectionElement>("#overview-top-dirs-table tbody");
    if (topDirsBody) {
      if (data.top_directories.length === 0) {
        topDirsBody.innerHTML = `<tr><td colspan="3" class="empty-state">No directories indexed.</td></tr>`;
      } else {
        topDirsBody.innerHTML = data.top_directories
          .map(
            (dir) => `
            <tr>
              <td><button type="button" class="link-btn mono" data-action="explore-dir" data-path="${escapeHtml(dir.full_path)}" data-volume="${dir.volume_id}" title="${escapeHtml(dir.display_path)}">${escapeHtml(dir.display_path)}</button></td>
              <td class="num">${escapeHtml(formatCount(dir.file_count))}</td>
              <td class="num">${escapeHtml(formatBytes(dir.size))}</td>
            </tr>
          `,
          )
          .join("");
      }
    }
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
        return;
      }

      const volumeTarget = (event.target as Element | null)?.closest<SVGElement>("[data-volume-id]");
      if (volumeTarget && volumeTarget.closest("#overview-volume-chart") !== null) {
        const rawVolumeId = volumeTarget.dataset["volumeId"] ?? "";
        const volumeId = Number.parseInt(rawVolumeId, 10);
        if (Number.isFinite(volumeId)) {
          const volume = this.volumes.find((entry) => entry.id === volumeId);
          this.nav.navigateToExplorer(volume?.mount_point ?? "", volumeId);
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

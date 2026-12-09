/**
 * Overview view controller: KPI tiles, volumes table & bar chart, category donut,
 * daemon health & controls, and top directories.
 */

import { formatBytes } from "@cli-tools/web-theme";

import { apiGet, apiPost, escapeHtml, formatCount, formatShareBps, formatUptime } from "../api";
import type { AppNavigator, DaemonStatusSnapshot, OverviewResponse } from "../types";

export class OverviewController {
  private readonly nav: AppNavigator;
  private isPaused = false;
  private latestGeneration = -1;

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindStaticControls();
  }

  /** Fetches and renders the overview snapshot. */
  async refresh(force = false): Promise<void> {
    const data = await apiGet<OverviewResponse>("/api/overview");
    if (!force && data.generation === this.latestGeneration) {
      this.renderStatus(data.status);
      return;
    }
    this.latestGeneration = data.generation;
    this.nav.updateVolumesList(data.volumes);
    this.render(data);
  }

  /** Updates the daemon health card and pause/resume label from an SSE status snapshot. */
  renderStatus(status: DaemonStatusSnapshot): void {
    this.isPaused = status.is_paused;

    const pauseButton = document.getElementById("btn-daemon-pause");
    if (pauseButton) {
      pauseButton.textContent = status.is_paused ? "Resume" : "Pause";
      pauseButton.toggleAttribute("disabled", !status.daemon_connected);
    }
    for (const buttonId of ["btn-daemon-rescan", "btn-daemon-prune"]) {
      const button = document.getElementById(buttonId);
      button?.toggleAttribute("disabled", !status.daemon_connected);
    }

    const healthGrid = document.getElementById("overview-health-grid");
    if (healthGrid) {
      const sourceLabel =
        status.source === "embedded_daemon"
          ? "Embedded Daemon (in-process)"
          : status.source === "daemon_ipc"
            ? "Daemon IPC"
            : "Offline redb Snapshot";
      healthGrid.innerHTML = `
        <div class="health-kv"><span class="k">Source</span><span class="v">${escapeHtml(sourceLabel)}</span></div>
        <div class="health-kv"><span class="k">State</span><span class="v">${escapeHtml(status.state)}</span></div>
        <div class="health-kv"><span class="k">Uptime</span><span class="v">${escapeHtml(formatUptime(status.uptime_seconds))}</span></div>
        <div class="health-kv"><span class="k">Pending Queue</span><span class="v">${escapeHtml(formatCount(status.pending_changes))}</span></div>
        <div class="health-kv"><span class="k">Index Gen</span><span class="v">#${escapeHtml(formatCount(status.index_generation))}</span></div>
        <div class="health-kv"><span class="k">DB Size</span><span class="v">${escapeHtml(formatBytes(status.database_bytes))}</span></div>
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

    const volumesBody = document.getElementById("overview-volumes-body");
    if (volumesBody) {
      if (data.volumes.length === 0) {
        volumesBody.innerHTML = `<tr><td colspan="5" class="empty-state">No volumes indexed yet.</td></tr>`;
      } else {
        volumesBody.innerHTML = data.volumes
          .map((volume) => {
            const name = volume.label ? `${volume.mount_point} (${volume.label})` : volume.mount_point;
            const statusClass = volume.is_online ? "badge-online" : "badge-offline";
            const statusText = volume.is_online ? "Online" : "Offline";
            return `
              <tr data-volume-id="${volume.id}" data-mount="${escapeHtml(volume.mount_point)}">
                <td><button type="button" class="link-btn" data-action="explore-volume" data-path="${escapeHtml(volume.mount_point)}" data-volume="${volume.id}">${escapeHtml(name)}</button></td>
                <td><span class="badge-pill">${escapeHtml(volume.volume_type)}</span></td>
                <td><span class="badge-pill ${statusClass}">${statusText}</span></td>
                <td class="num">${escapeHtml(formatCount(volume.file_count))}</td>
                <td class="num">${escapeHtml(formatBytes(volume.total_size))} <span class="muted">(${formatShareBps(volume.share_bps)})</span></td>
              </tr>
            `;
          })
          .join("");
      }
    }

    const categoryDonut = document.getElementById("overview-category-donut");
    if (categoryDonut) {
      categoryDonut.innerHTML = data.category_donut_svg;
      this.nav.rebindCharts(categoryDonut);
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

    const topDirsBody = document.getElementById("overview-top-dirs-body");
    if (topDirsBody) {
      if (data.top_directories.length === 0) {
        topDirsBody.innerHTML = `<tr><td colspan="4" class="empty-state">No directories indexed.</td></tr>`;
      } else {
        topDirsBody.innerHTML = data.top_directories
          .map(
            (dir) => `
            <tr>
              <td><button type="button" class="link-btn mono" data-action="explore-dir" data-path="${escapeHtml(dir.full_path)}" data-volume="${dir.volume_id}" title="${escapeHtml(dir.display_path)}">${escapeHtml(dir.display_path)}</button></td>
              <td class="num">${escapeHtml(formatCount(dir.file_count))}</td>
              <td class="num">${escapeHtml(formatBytes(dir.size))}</td>
              <td class="num">${formatShareBps(dir.share_bps)}</td>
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
      if (!target) {
        return;
      }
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
    });

    this.bindDaemonButton("btn-daemon-rescan", () => "/api/daemon/rescan");
    this.bindDaemonButton("btn-daemon-pause", () => (this.isPaused ? "/api/daemon/resume" : "/api/daemon/pause"));
    this.bindDaemonButton("btn-daemon-prune", () => "/api/daemon/prune");
    this.bindDaemonButton("btn-index-refresh", () => "/api/index/refresh");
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

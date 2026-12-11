/**
 * Directory Explorer view controller: recursive size drilldown, breadcrumbs,
 * size-share bars, reveal/trash actions, and jump-to-search.
 */

import { formatBytes } from "@cli-tools/web-theme";

import { apiGet, buildQueryString, escapeHtml, formatCount, formatTimestamp, revealPath, trashPaths } from "../api";
import { entryIcon, shareBar } from "../markup";
import { confirmTrashModal } from "../modal";
import type { AppNavigator, ExplorerResponse, VolumeOverviewRow } from "../types";

export class ExplorerController {
  private readonly nav: AppNavigator;
  private currentPath = "";
  private currentVolumeId: number | null = null;
  private currentSort = "size";
  private latestResponse: ExplorerResponse | null = null;

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindControls();
  }

  /** Navigates to `path` (and optional `volumeId`) and refreshes the explorer table. */
  async navigate(path: string, volumeId: number | null = null): Promise<void> {
    this.currentPath = path;
    this.currentVolumeId = volumeId;
    const volumeSelect = document.getElementById("explorer-volume") as HTMLSelectElement | null;
    if (volumeSelect) {
      volumeSelect.value = volumeId === null ? "" : String(volumeId);
    }
    await this.refresh();
  }

  /** Synchronizes the volume dropdown options when the overview reloads volume metadata. */
  updateVolumes(volumes: VolumeOverviewRow[]): void {
    const select = document.getElementById("explorer-volume") as HTMLSelectElement | null;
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

  /** Fetches the current directory node and its sorted children. */
  async refresh(): Promise<void> {
    const query = buildQueryString({
      path: this.currentPath,
      volume_id: this.currentVolumeId,
      sort: this.currentSort,
      limit: 500,
    });
    const data = await apiGet<ExplorerResponse>(`/api/explorer${query}`);
    this.latestResponse = data;
    this.render(data);
  }

  private render(data: ExplorerResponse): void {
    const breadcrumbs = document.getElementById("explorer-breadcrumbs");
    if (breadcrumbs) {
      breadcrumbs.innerHTML = data.breadcrumbs
        .map((crumb, index) => {
          const separator = index > 0 ? `<span class="breadcrumb-sep">/</span>` : "";
          return `${separator}<button type="button" class="breadcrumb-btn" data-action="crumb" data-path="${escapeHtml(crumb.path)}">${escapeHtml(crumb.label)}</button>`;
        })
        .join("");
    }

    const summary = document.getElementById("explorer-summary");
    if (summary) {
      summary.innerHTML = `
        <span class="stat-chip"><strong>${escapeHtml(formatBytes(data.total_size))}</strong> total</span>
        <span class="stat-chip"><strong>${escapeHtml(formatCount(data.total_files))}</strong> files</span>
        <span class="stat-chip"><strong>${escapeHtml(formatCount(data.total_directories))}</strong> directories</span>
        <span class="stat-chip">Showing <strong>${escapeHtml(formatCount(data.children.length))}</strong> of <strong>${escapeHtml(formatCount(data.total_children))}</strong> entries</span>
      `;
    }

    const tbody = document.querySelector<HTMLTableSectionElement>("#explorer-table tbody");
    if (!tbody) {
      return;
    }
    if (data.children.length === 0) {
      tbody.innerHTML = `<tr><td colspan="6" class="empty-state">No entries inside this directory.</td></tr>`;
      return;
    }

    const allowMutations = this.nav.config.allowMutations;
    tbody.innerHTML = data.children
      .map((child) => {
        const name = escapeHtml(child.name);
        const nameMarkup = child.is_directory
          ? `<button type="button" class="link-btn is-strong truncate" data-action="open-dir" data-path="${escapeHtml(child.full_path)}" data-volume="${child.volume_id}" title="${escapeHtml(child.display_path)}">${name}</button>`
          : `<span class="truncate" title="${escapeHtml(child.display_path)}">${name}</span>`;
        const filesLabel = child.is_directory ? formatCount(child.file_count) : "1";
        const trashBtn = allowMutations
          ? `<button type="button" class="btn btn-sm btn-ghost btn-danger" data-action="trash-item" data-path="${escapeHtml(child.full_path)}" title="Move to Trash">Trash</button>`
          : "";
        return `
          <tr>
            <td><div class="name-cell">${entryIcon(child.is_directory)}${nameMarkup}</div></td>
            <td class="num">${escapeHtml(filesLabel)}</td>
            <td class="num">${escapeHtml(formatBytes(child.size))}</td>
            <td>${shareBar(child.share_bps)}</td>
            <td class="num">${escapeHtml(formatTimestamp(child.modified_time))}</td>
            <td class="num">
              <div class="row-actions">
                <button type="button" class="btn btn-sm btn-ghost" data-action="reveal-item" data-path="${escapeHtml(child.full_path)}" title="Reveal in file manager">Reveal</button>
                ${trashBtn}
              </div>
            </td>
          </tr>
        `;
      })
      .join("");
  }

  private bindControls(): void {
    const view = document.getElementById("view-explorer");
    if (!view) {
      return;
    }

    const volumeSelect = document.getElementById("explorer-volume") as HTMLSelectElement | null;
    volumeSelect?.addEventListener("change", () => {
      const value = volumeSelect.value;
      this.currentVolumeId = value.length > 0 ? Number.parseInt(value, 10) : null;
      this.currentPath = "";
      void this.refresh();
    });

    const sortSelect = document.getElementById("explorer-sort") as HTMLSelectElement | null;
    sortSelect?.addEventListener("change", () => {
      this.currentSort = sortSelect.value || "size";
      void this.refresh();
    });

    const searchHereBtn = document.getElementById("btn-explorer-search-here");
    searchHereBtn?.addEventListener("click", () => {
      const prefix = this.latestResponse?.current_path ?? this.currentPath;
      this.nav.navigateToSearch({
        pathPrefix: prefix,
        volumeId: this.currentVolumeId === null ? "" : String(this.currentVolumeId),
      });
    });

    view.addEventListener("click", (event) => {
      const target = (event.target as HTMLElement | null)?.closest<HTMLElement>("[data-action]");
      if (!target) {
        return;
      }
      const action = target.dataset["action"];
      const path = target.dataset["path"] ?? "";
      if (action === "crumb") {
        this.currentPath = path;
        void this.refresh();
      } else if (action === "open-dir") {
        const volumeRaw = target.dataset["volume"];
        const volumeId = volumeRaw ? Number.parseInt(volumeRaw, 10) : this.currentVolumeId;
        this.currentPath = path;
        this.currentVolumeId = Number.isFinite(volumeId) ? volumeId : null;
        void this.refresh();
      } else if (action === "reveal-item" && path.length > 0) {
        void this.handleReveal(path);
      } else if (action === "trash-item" && path.length > 0) {
        void this.handleTrash(path);
      }
    });
  }

  private async handleReveal(path: string): Promise<void> {
    try {
      const result = await revealPath(this.nav.config.csrfToken, path);
      this.nav.notify(result.message || "Revealed in file manager.", "positive");
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
  }

  private async handleTrash(path: string): Promise<void> {
    const confirmed = await confirmTrashModal([path]);
    if (!confirmed) {
      return;
    }
    try {
      const report = await trashPaths(this.nav.config.csrfToken, [path]);
      if (report.failed > 0) {
        const reason = report.results.find((item) => !item.ok)?.message ?? "Trash failed";
        this.nav.notify(reason, "danger");
      } else if (report.warnings.length > 0) {
        this.nav.notify(report.warnings[0] ?? "Trashed with index warning.", "warning");
      } else {
        this.nav.notify("Moved item to Trash.", "positive");
      }
      await this.refresh();
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
  }
}

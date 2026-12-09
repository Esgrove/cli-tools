/**
 * Interactive Search view controller: debounced live search, multi-facet filters,
 * column sorting, pagination, bulk selection, Reveal/Move/Trash actions, and CSV export.
 */

import { copyToClipboard, formatBytes } from "@cli-tools/web-theme";

import {
  apiGet,
  buildQueryString,
  escapeHtml,
  formatCount,
  formatTimestamp,
  movePaths,
  parseSizeInput,
  revealPath,
  trashPaths,
} from "../api";
import { confirmTrashModal, promptMoveModal } from "../modal";
import type { AppNavigator, SearchPreset, SearchResponse, SearchResultDto, VolumeOverviewRow } from "../types";

export class SearchController {
  private readonly nav: AppNavigator;
  private page = 1;
  private sortBy = "relevance";
  private sortDirection: "asc" | "desc" = "desc";
  private debounceTimer: number | null = null;
  private abortController: AbortController | null = null;
  private latestItems: SearchResultDto[] = [];
  private latestTotalMatches = 0;
  private readonly selectedPaths = new Set<string>();

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.bindControls();
  }

  /** Applies a filter preset (for example when jumping from Overview/Metrics/Explorer) and runs search. */
  async applyPreset(preset: SearchPreset): Promise<void> {
    this.setInputValue("search-query-input", preset.query ?? "");
    this.setSelectValue("search-mode-select", preset.mode ?? "auto");
    this.setSelectValue("search-kind-select", preset.kind ?? "all");
    this.setSelectValue("search-volume-select", preset.volumeId ?? "");
    this.setSelectValue("search-category-select", preset.category ?? "");
    this.setInputValue("search-ext-input", preset.extensions ?? "");
    this.setInputValue("search-prefix-input", preset.pathPrefix ?? "");
    this.setInputValue("search-min-size-input", preset.minSize ?? "");
    this.setInputValue("search-max-size-input", preset.maxSize ?? "");
    this.page = 1;
    this.selectedPaths.clear();
    await this.refresh();
  }

  /** Focuses the search input field. */
  focusQuery(): void {
    const input = document.getElementById("search-query-input") as HTMLInputElement | null;
    input?.focus();
    input?.select();
  }

  /** Updates the volume filter dropdown when overview metadata refreshes. */
  updateVolumes(volumes: VolumeOverviewRow[]): void {
    const select = document.getElementById("search-volume-select") as HTMLSelectElement | null;
    if (!select) {
      return;
    }
    const previous = select.value;
    select.innerHTML = `<option value="">All</option>${volumes
      .map((vol) => {
        const label = vol.label ? `${vol.mount_point} (${vol.label})` : vol.mount_point;
        return `<option value="${vol.id}">${escapeHtml(label)}</option>`;
      })
      .join("")}`;
    select.value = previous;
  }

  /** Executes the active search query against `/api/search`. */
  async refresh(): Promise<void> {
    if (this.abortController) {
      this.abortController.abort();
    }
    const controller = new AbortController();
    this.abortController = controller;

    const queryText = this.getInputValue("search-query-input");
    const mode = this.getSelectValue("search-mode-select") || "auto";
    const kind = this.getSelectValue("search-kind-select") || "all";
    const volumeId = this.getSelectValue("search-volume-select");
    const category = this.getSelectValue("search-category-select");
    const extensions = this.getInputValue("search-ext-input");
    const pathPrefix = this.getInputValue("search-prefix-input");
    const minSize = parseSizeInput(this.getInputValue("search-min-size-input"));
    const maxSize = parseSizeInput(this.getInputValue("search-max-size-input"));
    const caseSensitive = this.getCheckboxValue("search-case-checkbox");
    const dotPatterns = this.getCheckboxValue("search-dots-checkbox");

    const queryString = buildQueryString({
      q: queryText,
      mode,
      kind,
      volume_id: volumeId,
      category,
      ext: extensions,
      path_prefix: pathPrefix,
      min_size: minSize,
      max_size: maxSize,
      case_sensitive: caseSensitive ? "true" : undefined,
      dot_patterns: dotPatterns ? "true" : undefined,
      sort: this.sortBy,
      dir: this.sortDirection,
      page: this.page,
      page_size: this.nav.config.defaultPageSize,
    });

    try {
      const response = await apiGet<SearchResponse>(`/api/search${queryString}`, controller.signal);
      this.latestItems = response.items;
      this.latestTotalMatches = response.total_matches;
      this.pruneSelection();
      this.render(response);
    } catch (error) {
      if (error instanceof DOMException && error.name === "AbortError") {
        return;
      }
      const message = error instanceof Error ? error.message : String(error);
      this.nav.notify(message, "danger");
    }
  }

  private render(data: SearchResponse): void {
    const summary = document.getElementById("search-summary-text");
    if (summary) {
      summary.textContent = `${formatCount(data.total_matches)} matches · ${formatBytes(data.total_bytes)} · ${data.elapsed_ms.toFixed(1)} ms`;
    }

    const totalPages = Math.max(1, Math.ceil(data.total_matches / Math.max(1, data.page_size)));
    const pageInfo = document.getElementById("search-page-info");
    if (pageInfo) {
      pageInfo.textContent = `Page ${data.page} of ${totalPages}`;
    }

    const prevButton = document.getElementById("search-prev-btn") as HTMLButtonElement | null;
    const nextButton = document.getElementById("search-next-btn") as HTMLButtonElement | null;
    if (prevButton) {
      prevButton.disabled = data.page <= 1;
    }
    if (nextButton) {
      nextButton.disabled = data.page >= totalPages;
    }

    this.updateSortHeaders();
    this.updateBulkBar();

    const tbody = document.getElementById("search-results-body");
    if (!tbody) {
      return;
    }

    if (data.items.length === 0) {
      tbody.innerHTML = `<tr><td colspan="6" class="empty-state">No matching files or directories found.</td></tr>`;
      return;
    }

    const allowMutations = this.nav.config.allowMutations;
    tbody.innerHTML = data.items
      .map((item) => {
        const checked = this.selectedPaths.has(item.full_path) ? "checked" : "";
        const kindBadge = item.is_directory ? "DIR" : item.extension ? `.${item.extension}` : "FILE";
        const nameMarkup = item.is_directory
          ? `<button type="button" class="link-btn" data-action="explore-result" data-path="${escapeHtml(item.full_path)}" data-volume="${item.volume_id}"><strong>${escapeHtml(item.name)}</strong></button>`
          : `<span>${escapeHtml(item.name)}</span>`;
        const parentPath = extractParentPath(item.display_path);
        const mutationButtons = allowMutations
          ? `
            <button type="button" class="btn btn-sm" data-action="move-one" data-path="${escapeHtml(item.full_path)}" title="Move">Move</button>
            <button type="button" class="btn btn-sm btn-danger" data-action="trash-one" data-path="${escapeHtml(item.full_path)}" title="Move to Trash">Trash</button>
          `
          : "";
        return `
          <tr>
            <td class="col-check"><input type="checkbox" class="search-row-check" data-path="${escapeHtml(item.full_path)}" ${checked} aria-label="Select ${escapeHtml(item.name)}"></td>
            <td><span class="badge-pill">${escapeHtml(kindBadge)}</span> ${nameMarkup}</td>
            <td class="path-cell" title="${escapeHtml(item.display_path)}">${escapeHtml(parentPath)}</td>
            <td class="num">${item.is_directory ? "—" : escapeHtml(formatBytes(item.size))}</td>
            <td class="num">${escapeHtml(formatTimestamp(item.modified_time))}</td>
            <td class="num">
              <div class="row-actions">
                <button type="button" class="btn btn-sm" data-action="reveal-one" data-path="${escapeHtml(item.full_path)}" title="Reveal in file manager">Reveal</button>
                <button type="button" class="btn btn-sm" data-action="copy-path" data-path="${escapeHtml(item.display_path)}" title="Copy path">Copy</button>
                ${mutationButtons}
              </div>
            </td>
          </tr>
        `;
      })
      .join("");
  }

  private bindControls(): void {
    const view = document.getElementById("view-search");
    if (!view) {
      return;
    }

    const scheduleSearch = (): void => {
      this.page = 1;
      if (this.debounceTimer !== null) {
        window.clearTimeout(this.debounceTimer);
      }
      this.debounceTimer = window.setTimeout(() => {
        this.debounceTimer = null;
        void this.refresh();
      }, 140);
    };

    for (const inputId of [
      "search-query-input",
      "search-ext-input",
      "search-prefix-input",
      "search-min-size-input",
      "search-max-size-input",
    ]) {
      document.getElementById(inputId)?.addEventListener("input", scheduleSearch);
    }

    for (const changeId of [
      "search-mode-select",
      "search-kind-select",
      "search-volume-select",
      "search-category-select",
      "search-case-checkbox",
      "search-dots-checkbox",
    ]) {
      document.getElementById(changeId)?.addEventListener("change", () => {
        this.page = 1;
        void this.refresh();
      });
    }

    document.getElementById("search-clear-btn")?.addEventListener("click", () => {
      void this.applyPreset({});
    });

    document.getElementById("search-prev-btn")?.addEventListener("click", () => {
      if (this.page > 1) {
        this.page -= 1;
        void this.refresh();
      }
    });

    document.getElementById("search-next-btn")?.addEventListener("click", () => {
      const totalPages = Math.max(1, Math.ceil(this.latestTotalMatches / Math.max(1, this.nav.config.defaultPageSize)));
      if (this.page < totalPages) {
        this.page += 1;
        void this.refresh();
      }
    });

    document.getElementById("search-select-all")?.addEventListener("change", (event) => {
      const checked = (event.target as HTMLInputElement).checked;
      for (const item of this.latestItems) {
        if (checked) {
          this.selectedPaths.add(item.full_path);
        } else {
          this.selectedPaths.delete(item.full_path);
        }
      }
      this.syncCheckboxes();
      this.updateBulkBar();
    });

    document.getElementById("bulk-reveal-btn")?.addEventListener("click", () => {
      const first = this.selectedPaths.values().next().value;
      if (first) {
        void this.handleReveal(first);
      }
    });

    document.getElementById("bulk-move-btn")?.addEventListener("click", () => {
      void this.handleMove(Array.from(this.selectedPaths));
    });

    document.getElementById("bulk-trash-btn")?.addEventListener("click", () => {
      void this.handleTrash(Array.from(this.selectedPaths));
    });

    document.getElementById("search-export-csv-btn")?.addEventListener("click", () => {
      this.exportCurrentPageCsv();
    });

    view.addEventListener("change", (event) => {
      const checkbox = (event.target as HTMLElement | null)?.closest<HTMLInputElement>(".search-row-check");
      if (!checkbox) {
        return;
      }
      const path = checkbox.dataset["path"] ?? "";
      if (path.length === 0) {
        return;
      }
      if (checkbox.checked) {
        this.selectedPaths.add(path);
      } else {
        this.selectedPaths.delete(path);
      }
      this.updateBulkBar();
    });

    view.addEventListener("click", (event) => {
      const sortHeader = (event.target as HTMLElement | null)?.closest<HTMLElement>("th[data-sort]");
      if (sortHeader) {
        const key = sortHeader.dataset["sort"] ?? "relevance";
        if (this.sortBy === key) {
          this.sortDirection = this.sortDirection === "asc" ? "desc" : "asc";
        } else {
          this.sortBy = key;
          this.sortDirection = key === "name" || key === "path" ? "asc" : "desc";
        }
        this.page = 1;
        void this.refresh();
        return;
      }

      const target = (event.target as HTMLElement | null)?.closest<HTMLElement>("[data-action]");
      if (!target) {
        return;
      }
      const action = target.dataset["action"];
      const path = target.dataset["path"] ?? "";
      if (action === "explore-result") {
        const volumeRaw = target.dataset["volume"];
        const volumeId = volumeRaw ? Number.parseInt(volumeRaw, 10) : null;
        this.nav.navigateToExplorer(path, Number.isFinite(volumeId) ? volumeId : null);
      } else if (action === "reveal-one" && path.length > 0) {
        void this.handleReveal(path);
      } else if (action === "copy-path" && path.length > 0) {
        void this.copyPath(path);
      } else if (action === "move-one" && path.length > 0) {
        void this.handleMove([path]);
      } else if (action === "trash-one" && path.length > 0) {
        void this.handleTrash([path]);
      }
    });
  }

  private async handleReveal(path: string): Promise<void> {
    try {
      const response = await revealPath(this.nav.config.csrfToken, path);
      this.nav.notify(response.message || "Revealed in file manager.", "positive");
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
  }

  private async copyPath(path: string): Promise<void> {
    const copied = await copyToClipboard(path);
    if (copied) {
      this.nav.notify("Copied path to clipboard.", "positive");
    } else {
      this.nav.notify("Clipboard copy unavailable in this browser context.", "warning");
    }
  }

  private async handleTrash(paths: string[]): Promise<void> {
    if (paths.length === 0) {
      return;
    }
    const confirmed = await confirmTrashModal(paths);
    if (!confirmed) {
      return;
    }
    try {
      const report = await trashPaths(this.nav.config.csrfToken, paths);
      for (const item of report.results) {
        if (item.ok) {
          this.selectedPaths.delete(item.source_path);
        }
      }
      if (report.failed > 0) {
        this.nav.notify(
          `Trashed ${report.succeeded}, failed ${report.failed}.`,
          report.succeeded > 0 ? "warning" : "danger",
        );
      } else {
        this.nav.notify(`Moved ${report.succeeded} item(s) to Trash.`, "positive");
      }
      await this.refresh();
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
  }

  private async handleMove(paths: string[]): Promise<void> {
    if (paths.length === 0) {
      return;
    }
    const result = await promptMoveModal(paths);
    if (!result) {
      return;
    }
    try {
      const report = await movePaths(this.nav.config.csrfToken, paths, result.destinationDir, result.overwrite);
      for (const item of report.results) {
        if (item.ok) {
          this.selectedPaths.delete(item.source_path);
        }
      }
      if (report.failed > 0) {
        this.nav.notify(
          `Moved ${report.succeeded}, failed ${report.failed}.`,
          report.succeeded > 0 ? "warning" : "danger",
        );
      } else {
        this.nav.notify(`Moved ${report.succeeded} item(s).`, "positive");
      }
      await this.refresh();
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
  }

  private exportCurrentPageCsv(): void {
    if (this.latestItems.length === 0) {
      this.nav.notify("No rows to export.", "warning");
      return;
    }
    const header = ["name", "path", "type", "size_bytes", "modified_unix", "category", "extension"];
    const rows = this.latestItems.map((item) =>
      [
        item.name,
        item.display_path,
        item.is_directory ? "directory" : "file",
        String(item.size),
        item.modified_time === null ? "" : String(item.modified_time),
        item.category,
        item.extension,
      ]
        .map(csvEscape)
        .join(","),
    );
    const blob = new Blob([[header.join(","), ...rows].join("\n")], {
      type: "text/csv;charset=utf-8",
    });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = "filefind-search-results.csv";
    link.click();
    URL.revokeObjectURL(url);
  }

  private updateSortHeaders(): void {
    const headers = document.querySelectorAll<HTMLElement>("#search-results-table th[data-sort]");
    for (const header of headers) {
      header.classList.remove("sort-asc", "sort-desc");
      if (header.dataset["sort"] === this.sortBy) {
        header.classList.add(this.sortDirection === "asc" ? "sort-asc" : "sort-desc");
      }
    }
  }

  private pruneSelection(): void {
    const visible = new Set(this.latestItems.map((item) => item.full_path));
    for (const selected of Array.from(this.selectedPaths)) {
      if (!visible.has(selected)) {
        this.selectedPaths.delete(selected);
      }
    }
  }

  private syncCheckboxes(): void {
    const checkboxes = document.querySelectorAll<HTMLInputElement>(".search-row-check");
    for (const checkbox of checkboxes) {
      const path = checkbox.dataset["path"] ?? "";
      checkbox.checked = this.selectedPaths.has(path);
    }
  }

  private updateBulkBar(): void {
    const count = this.selectedPaths.size;
    const bulkBar = document.getElementById("search-bulk-bar");
    const countLabel = document.getElementById("search-selected-count");
    if (bulkBar) {
      bulkBar.classList.toggle("hidden", count === 0);
    }
    if (countLabel) {
      countLabel.textContent = `${count} selected`;
    }
    const selectAll = document.getElementById("search-select-all") as HTMLInputElement | null;
    if (selectAll) {
      selectAll.checked = count > 0 && count === this.latestItems.length;
    }
    const allowMutations = this.nav.config.allowMutations;
    document.getElementById("bulk-move-btn")?.classList.toggle("hidden", !allowMutations);
    document.getElementById("bulk-trash-btn")?.classList.toggle("hidden", !allowMutations);
  }

  private getInputValue(id: string): string {
    return (document.getElementById(id) as HTMLInputElement | null)?.value.trim() ?? "";
  }

  private setInputValue(id: string, value: string): void {
    const element = document.getElementById(id) as HTMLInputElement | null;
    if (element) {
      element.value = value;
    }
  }

  private getSelectValue(id: string): string {
    return (document.getElementById(id) as HTMLSelectElement | null)?.value ?? "";
  }

  private setSelectValue(id: string, value: string): void {
    const element = document.getElementById(id) as HTMLSelectElement | null;
    if (element) {
      element.value = value;
    }
  }

  private getCheckboxValue(id: string): boolean {
    return (document.getElementById(id) as HTMLInputElement | null)?.checked ?? false;
  }
}

/** Extracts the parent directory portion from a full display path. */
export function extractParentPath(path: string): string {
  const slashIndex = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  if (slashIndex <= 0) {
    return path;
  }
  return path.slice(0, slashIndex);
}

/** Escapes a single CSV field per RFC 4180. */
export function csvEscape(value: string): string {
  if (value.includes(",") || value.includes('"') || value.includes("\n")) {
    return `"${value.replaceAll('"', '""')}"`;
  }
  return value;
}

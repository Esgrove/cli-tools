/**
 * Interactive Search view controller: debounced live search, multi-facet filters,
 * column sorting, 0-based API pagination with 1-based labels, bulk selection, and file actions.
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
import { entryIcon, entryTypeTag } from "../markup";
import { confirmTrashModal, promptMoveModal } from "../modal";
import type { AppNavigator, SearchPreset, SearchResponse, SearchResultDto, VolumeOverviewRow } from "../types";

export interface PaginationState {
  /** Zero-based page index sent to `GET /api/search`. */
  zeroBasedPage: number;
  /** One-based page number displayed to the user. */
  displayPage: number;
  /** Total page count (always at least 1). */
  totalPages: number;
  /** Whether the Previous button should be enabled. */
  canPrev: boolean;
  /** Whether the Next button should be enabled. */
  canNext: boolean;
}

/** Computes pagination metadata from a 0-based Rust API page index, page size, and total matches. */
export function computePaginationState(zeroBasedPage: number, pageSize: number, totalMatches: number): PaginationState {
  const safePageSize = Math.max(1, pageSize);
  const totalPages = Math.max(1, Math.ceil(Math.max(0, totalMatches) / safePageSize));
  const clampedPage = Math.max(0, Math.min(zeroBasedPage, totalPages - 1));
  return {
    zeroBasedPage: clampedPage,
    displayPage: clampedPage + 1,
    totalPages,
    canPrev: clampedPage > 0,
    canNext: clampedPage + 1 < totalPages,
  };
}

export class SearchController {
  private readonly nav: AppNavigator;
  /** Zero-based page index sent to `GET /api/search`. */
  private page = 0;
  private sortBy = "name";
  private sortDirection: "asc" | "desc" = "asc";
  private debounceTimer: number | null = null;
  private abortController: AbortController | null = null;
  private latestItems: SearchResultDto[] = [];
  private latestTotalMatches = 0;
  private latestPageSize: number;
  private readonly selectedPaths = new Set<string>();

  constructor(nav: AppNavigator) {
    this.nav = nav;
    this.latestPageSize = nav.config.defaultPageSize;
    this.bindControls();
  }

  /** Applies a filter preset (for example when jumping from Overview/Metrics/Explorer) and runs search. */
  async applyPreset(preset: SearchPreset): Promise<void> {
    this.setInputValue("search-query", preset.query ?? "");
    this.setSelectValue("search-mode", preset.mode ?? "auto");
    this.setSelectValue("search-kind", preset.kind ?? "all");
    this.setSelectValue("search-volume", preset.volumeId ?? "");
    this.setSelectValue("search-category", preset.category ?? "");
    this.setInputValue("search-extensions", preset.extensions ?? "");
    this.setInputValue("search-path-prefix", preset.pathPrefix ?? "");
    this.setInputValue("search-min-size", preset.minSize ?? "");
    this.setInputValue("search-max-size", preset.maxSize ?? "");
    this.setCheckboxValue("search-or", false);
    this.setCheckboxValue("search-case", false);
    this.setCheckboxValue("search-dots", true);
    this.page = 0;
    this.selectedPaths.clear();
    await this.refresh();
  }

  /** Focuses the search input field. */
  focusQuery(): void {
    const input = document.getElementById("search-query") as HTMLInputElement | null;
    input?.focus();
    input?.select();
  }

  /** Updates the volume filter dropdown when overview metadata refreshes. */
  updateVolumes(volumes: VolumeOverviewRow[]): void {
    const select = document.getElementById("search-volume") as HTMLSelectElement | null;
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

  /** Executes the active search query against `/api/search`. */
  async refresh(): Promise<void> {
    if (this.abortController) {
      this.abortController.abort();
    }
    const controller = new AbortController();
    this.abortController = controller;

    const queryText = this.getInputValue("search-query");
    const mode = this.getSelectValue("search-mode") || "auto";
    const kind = this.getSelectValue("search-kind") || "all";
    const volumeId = this.getSelectValue("search-volume");
    const category = this.getSelectValue("search-category");
    const extensions = this.getInputValue("search-extensions");
    const pathPrefix = this.getInputValue("search-path-prefix");
    const minSize = parseSizeInput(this.getInputValue("search-min-size"));
    const maxSize = parseSizeInput(this.getInputValue("search-max-size"));
    const orTerms = this.getCheckboxValue("search-or");
    const caseSensitive = this.getCheckboxValue("search-case");
    const expandDots = this.getCheckboxValue("search-dots");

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
      or: orTerms ? "true" : undefined,
      case_sensitive: caseSensitive ? "true" : undefined,
      expand_dots: expandDots ? "true" : "false",
      sort: this.sortBy,
      dir: this.sortDirection,
      page: this.page,
      limit: this.nav.config.defaultPageSize,
    });

    try {
      const response = await apiGet<SearchResponse>(`/api/search${queryString}`, controller.signal);
      this.latestItems = response.items;
      this.latestTotalMatches = response.total_matches;
      this.latestPageSize = Math.max(1, response.page_size);
      const paging = computePaginationState(response.page, response.page_size, response.total_matches);
      this.page = paging.zeroBasedPage;
      this.pruneSelection();
      this.render(response, paging);
    } catch (error) {
      if (error instanceof DOMException && error.name === "AbortError") {
        return;
      }
      const message = error instanceof Error ? error.message : String(error);
      this.nav.notify(message, "danger");
    }
  }

  private render(data: SearchResponse, paging: PaginationState): void {
    const summary = document.getElementById("search-status-readout");
    if (summary) {
      summary.textContent = `${formatCount(data.total_matches)} matches · ${formatBytes(data.total_bytes)} · ${data.elapsed_ms.toFixed(1)} ms`;
    }

    const pageInfo = document.getElementById("search-page-info");
    if (pageInfo) {
      const rangeStart = data.total_matches === 0 ? 0 : data.offset + 1;
      const rangeEnd = data.offset + data.items.length;
      pageInfo.textContent =
        data.total_matches === 0
          ? "0 results · Page 1 of 1"
          : `Showing ${formatCount(rangeStart)}–${formatCount(rangeEnd)} of ${formatCount(data.total_matches)} · Page ${paging.displayPage} of ${paging.totalPages}`;
    }

    const prevButton = document.getElementById("btn-search-prev") as HTMLButtonElement | null;
    const nextButton = document.getElementById("btn-search-next") as HTMLButtonElement | null;
    if (prevButton) {
      prevButton.disabled = !paging.canPrev;
    }
    if (nextButton) {
      nextButton.disabled = !paging.canNext;
    }

    this.updateSortHeaders();
    this.updateBulkBar();

    const tbody = document.querySelector<HTMLTableSectionElement>("#search-results-table tbody");
    if (!tbody) {
      return;
    }

    if (data.items.length === 0) {
      tbody.innerHTML = `<tr><td colspan="7" class="empty-state">No matching files or directories found.</td></tr>`;
      return;
    }

    const allowMutations = this.nav.config.allowMutations;
    tbody.innerHTML = data.items
      .map((item) => {
        const fullPath = escapeHtml(item.full_path);
        const name = escapeHtml(item.name);
        const checked = this.selectedPaths.has(item.full_path) ? "checked" : "";
        const nameMarkup = item.is_directory
          ? `<button type="button" class="link-btn is-strong truncate" data-action="explore-result" data-path="${fullPath}" data-volume="${item.volume_id}" title="${name}">${name}</button>`
          : `<span class="truncate" title="${name}">${name}</span>`;
        const parentPath = escapeHtml(extractParentPath(item.display_path));
        const mutationButtons = allowMutations
          ? `
            <button type="button" class="btn btn-sm btn-ghost" data-action="move-one" data-path="${fullPath}" title="Move">Move</button>
            <button type="button" class="btn btn-sm btn-ghost btn-danger" data-action="trash-one" data-path="${fullPath}" title="Move to Trash">Trash</button>
          `
          : "";
        return `
          <tr>
            <td class="col-check"><input type="checkbox" class="search-row-check" data-path="${fullPath}" ${checked} aria-label="Select ${name}"></td>
            <td><div class="name-cell">${entryIcon(item.is_directory)}${nameMarkup}</div></td>
            <td class="col-type">${entryTypeTag(item.is_directory, item.extension)}</td>
            <td class="path-cell"><span class="truncate truncate-narrow" title="${escapeHtml(item.display_path)}">${parentPath}</span></td>
            <td class="num">${item.is_directory ? "—" : escapeHtml(formatBytes(item.size))}</td>
            <td class="num">${escapeHtml(formatTimestamp(item.modified_time))}</td>
            <td class="num">
              <div class="row-actions">
                <button type="button" class="btn btn-sm btn-ghost" data-action="reveal-one" data-path="${fullPath}" title="Reveal in file manager">Reveal</button>
                <button type="button" class="btn btn-sm btn-ghost" data-action="copy-path" data-path="${escapeHtml(item.display_path)}" title="Copy path">Copy</button>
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

    const form = document.getElementById("search-form") as HTMLFormElement | null;
    form?.addEventListener("submit", (event) => {
      event.preventDefault();
      this.page = 0;
      void this.refresh();
    });

    const scheduleSearch = (): void => {
      this.page = 0;
      if (this.debounceTimer !== null) {
        window.clearTimeout(this.debounceTimer);
      }
      this.debounceTimer = window.setTimeout(() => {
        this.debounceTimer = null;
        void this.refresh();
      }, 140);
    };

    for (const inputId of [
      "search-query",
      "search-extensions",
      "search-path-prefix",
      "search-min-size",
      "search-max-size",
    ]) {
      document.getElementById(inputId)?.addEventListener("input", scheduleSearch);
    }

    for (const changeId of [
      "search-mode",
      "search-kind",
      "search-volume",
      "search-category",
      "search-or",
      "search-case",
      "search-dots",
    ]) {
      document.getElementById(changeId)?.addEventListener("change", () => {
        this.page = 0;
        void this.refresh();
      });
    }

    document.getElementById("btn-search-reset")?.addEventListener("click", () => {
      void this.applyPreset({});
    });

    document.getElementById("btn-search-prev")?.addEventListener("click", () => {
      if (this.page > 0) {
        this.page -= 1;
        void this.refresh();
      }
    });

    document.getElementById("btn-search-next")?.addEventListener("click", () => {
      const paging = computePaginationState(this.page, this.latestPageSize, this.latestTotalMatches);
      if (paging.canNext) {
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

    document.getElementById("btn-bulk-copy")?.addEventListener("click", () => {
      const paths = Array.from(this.selectedPaths);
      if (paths.length > 0) {
        void this.copyPath(paths.join("\n"));
      }
    });

    document.getElementById("btn-bulk-move")?.addEventListener("click", () => {
      void this.handleMove(Array.from(this.selectedPaths));
    });

    document.getElementById("btn-bulk-trash")?.addEventListener("click", () => {
      void this.handleTrash(Array.from(this.selectedPaths));
    });

    document.getElementById("btn-bulk-clear")?.addEventListener("click", () => {
      this.selectedPaths.clear();
      this.syncCheckboxes();
      this.updateBulkBar();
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
        const key = sortHeader.dataset["sort"] ?? "name";
        if (this.sortBy === key) {
          this.sortDirection = this.sortDirection === "asc" ? "desc" : "asc";
        } else {
          this.sortBy = key;
          this.sortDirection = key === "name" || key === "path" ? "asc" : "desc";
        }
        this.page = 0;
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
      } else if (report.warnings.length > 0) {
        this.nav.notify(report.warnings[0] ?? "Trashed with index warning.", "warning");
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
      } else if (report.warnings.length > 0) {
        this.nav.notify(report.warnings[0] ?? "Moved with index warning.", "warning");
      } else {
        this.nav.notify(`Moved ${report.succeeded} item(s).`, "positive");
      }
      await this.refresh();
    } catch (error) {
      this.nav.notify(error instanceof Error ? error.message : String(error), "danger");
    }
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
    document.getElementById("btn-bulk-move")?.classList.toggle("hidden", !allowMutations);
    document.getElementById("btn-bulk-trash")?.classList.toggle("hidden", !allowMutations);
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

  private setCheckboxValue(id: string, checked: boolean): void {
    const element = document.getElementById(id) as HTMLInputElement | null;
    if (element) {
      element.checked = checked;
    }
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

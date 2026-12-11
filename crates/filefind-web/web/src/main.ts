/**
 * Application entry point for the filefind local web dashboard.
 * Wires the light and dark theme radios, tab navigation, SVG hover tooltips, SSE live status updates,
 * and keyboard shortcuts across the Overview, Search, Explorer, and Metrics views.
 */

import { formatBytes, initChartHoverInteractions, initThemeRadios, positionTooltip } from "@cli-tools/web-theme";

import { apiPost, formatCount, readRuntimeConfig } from "./api";
import { showToast } from "./modal";
import type { AppNavigator, DaemonStatusSnapshot, SearchPreset, TabName, VolumeOverviewRow } from "./types";
import { ExplorerController } from "./views/explorer";
import { MetricsController } from "./views/metrics";
import { OverviewController } from "./views/overview";
import { SearchController } from "./views/search";

const VALID_TABS: readonly TabName[] = ["overview", "search", "explorer", "metrics"];

/** Parses a hash fragment such as `#search` into a valid `TabName`. */
export function parseTabFromHash(hash: string): TabName {
  const cleaned = hash.replace(/^#/, "").trim().toLowerCase();
  if ((VALID_TABS as readonly string[]).includes(cleaned)) {
    return cleaned as TabName;
  }
  return "overview";
}

class FilefindApp {
  private activeTab: TabName = "overview";
  private lastKnownGeneration = -1;
  private isPaused = false;
  private sseRefreshTimer: number | null = null;
  private readonly tooltip: HTMLElement;
  private readonly overview: OverviewController;
  private readonly search: SearchController;
  private readonly explorer: ExplorerController;
  private readonly metrics: MetricsController;
  private readonly nav: AppNavigator;

  constructor() {
    const config = readRuntimeConfig();
    this.tooltip = document.getElementById("chart-tooltip") ?? document.createElement("div");

    this.nav = {
      config,
      tooltip: this.tooltip,
      navigateToSearch: (preset: SearchPreset) => {
        this.switchTab("search", false);
        void this.search.applyPreset(preset);
      },
      navigateToExplorer: (path: string, volumeId?: number | null) => {
        this.switchTab("explorer", false);
        void this.explorer.navigate(path, volumeId ?? null);
      },
      notify: (message, tone) => {
        showToast(message, tone);
      },
      refreshActiveView: () => this.refreshActiveView(),
      rebindCharts: (root?: ParentNode) => {
        const element = root instanceof Element ? root : null;
        const chartRoot = element?.closest<HTMLElement>("[data-chart-root]") ?? null;
        if (chartRoot) {
          delete chartRoot.dataset.chartHoverBound;
          initChartHoverInteractions(this.tooltip, chartRoot.parentElement ?? document);
          bindDataTooltips(this.tooltip, chartRoot);
        } else {
          const scope = root ?? document;
          initChartHoverInteractions(this.tooltip, scope);
          bindDataTooltips(this.tooltip, scope);
        }
      },
      updateVolumesList: (volumes: VolumeOverviewRow[]) => {
        this.search.updateVolumes(volumes);
        this.explorer.updateVolumes(volumes);
        this.metrics.updateVolumes(volumes);
      },
    };

    this.overview = new OverviewController(this.nav);
    this.search = new SearchController(this.nav);
    this.explorer = new ExplorerController(this.nav);
    this.metrics = new MetricsController(this.nav);
  }

  /** Boots the dashboard UI, initial tab data, SSE stream, and keyboard shortcuts. */
  async start(): Promise<void> {
    initThemeRadios("filefind-web-theme", "theme");
    this.bindTabs();
    this.bindHeaderActions();
    this.bindKeyboardShortcuts();

    const initialTab = parseTabFromHash(window.location.hash);
    // Load overview metadata first so volume selectors and header totals are populated on every tab.
    await this.overview
      .refresh(true)
      .then((overview) => {
        if (overview) {
          this.applyOverviewTotals(overview.total_files, overview.total_bytes);
          this.applyStatusSnapshot(overview.status, false);
        }
      })
      .catch((error) => {
        showToast(error instanceof Error ? error.message : String(error), "danger");
      });

    this.switchTab(initialTab, initialTab !== "overview");
    this.connectEventStream();
  }

  private switchTab(tab: TabName, shouldRefresh = true): void {
    this.activeTab = tab;
    if (window.location.hash !== `#${tab}`) {
      window.history.replaceState(null, "", `#${tab}`);
    }

    for (const candidate of VALID_TABS) {
      const panel = document.getElementById(`view-${candidate}`);
      panel?.classList.toggle("hidden", candidate !== tab);
      const button = document.querySelector<HTMLButtonElement>(`.tab-btn[data-tab="${candidate}"]`);
      if (button) {
        button.classList.toggle("is-active", candidate === tab);
        button.setAttribute("aria-selected", candidate === tab ? "true" : "false");
      }
    }

    if (shouldRefresh) {
      void this.refreshActiveView();
    }
  }

  private async refreshActiveView(): Promise<void> {
    try {
      if (this.activeTab === "overview") {
        const overview = await this.overview.refresh(true);
        if (overview) {
          this.applyOverviewTotals(overview.total_files, overview.total_bytes);
          this.applyStatusSnapshot(overview.status, false);
        }
      } else if (this.activeTab === "search") {
        await this.search.refresh();
      } else if (this.activeTab === "explorer") {
        await this.explorer.refresh();
      } else if (this.activeTab === "metrics") {
        await this.metrics.refresh();
      }
    } catch (error) {
      showToast(error instanceof Error ? error.message : String(error), "danger");
    }
  }

  private bindTabs(): void {
    const navBar = document.getElementById("nav-tabs") ?? document.querySelector(".tab-bar");
    navBar?.addEventListener("click", (event) => {
      const button = (event.target as HTMLElement | null)?.closest<HTMLButtonElement>(".tab-btn");
      const tab = button?.dataset["tab"] as TabName | undefined;
      if (tab && (VALID_TABS as readonly string[]).includes(tab)) {
        this.switchTab(tab, true);
      }
    });

    window.addEventListener("hashchange", () => {
      const next = parseTabFromHash(window.location.hash);
      if (next !== this.activeTab) {
        this.switchTab(next, true);
      }
    });
  }

  private bindHeaderActions(): void {
    const refreshButton = document.getElementById("btn-refresh") as HTMLButtonElement | null;
    refreshButton?.addEventListener("click", () => {
      void this.runHeaderAction(refreshButton, "/api/index/refresh");
    });

    const rescanButton = document.getElementById("btn-rescan") as HTMLButtonElement | null;
    rescanButton?.addEventListener("click", () => {
      void this.runHeaderAction(rescanButton, "/api/daemon/rescan");
    });

    const pauseButton = document.getElementById("btn-pause-resume") as HTMLButtonElement | null;
    pauseButton?.addEventListener("click", () => {
      const endpoint = this.isPaused ? "/api/daemon/resume" : "/api/daemon/pause";
      void this.runHeaderAction(pauseButton, endpoint);
    });
  }

  private async runHeaderAction(button: HTMLButtonElement, endpoint: string): Promise<void> {
    button.disabled = true;
    try {
      const response = await apiPost<{ ok: boolean; message: string }>(endpoint, this.nav.config.csrfToken);
      showToast(response.message || "Action completed.", "positive");
      await this.refreshActiveView();
    } catch (error) {
      showToast(error instanceof Error ? error.message : String(error), "danger");
    } finally {
      button.disabled = false;
    }
  }

  private bindKeyboardShortcuts(): void {
    document.addEventListener("keydown", (event) => {
      const activeTag = (document.activeElement?.tagName ?? "").toLowerCase();
      const typing = activeTag === "input" || activeTag === "textarea" || activeTag === "select";
      if (!typing && event.key === "/") {
        event.preventDefault();
        this.switchTab("search", false);
        this.search.focusQuery();
      }
    });
  }

  private connectEventStream(): void {
    if (typeof EventSource === "undefined") {
      return;
    }
    const source = new EventSource("/api/daemon/events");
    source.addEventListener("status", (event) => {
      try {
        const snapshot = JSON.parse((event as MessageEvent<string>).data) as DaemonStatusSnapshot;
        this.applyStatusSnapshot(snapshot, true);
      } catch {
        // Ignore malformed event payloads.
      }
    });
    source.addEventListener("error", () => {
      this.setHeaderStatus("Reconnecting…", "offline");
    });
  }

  private applyOverviewTotals(totalFiles: number, totalBytes: number): void {
    const filesPill = document.getElementById("header-files-pill");
    if (filesPill) {
      filesPill.textContent = `${formatCount(totalFiles)} files`;
    }
    const sizePill = document.getElementById("header-size-pill");
    if (sizePill) {
      sizePill.textContent = formatBytes(totalBytes);
    }
  }

  private applyStatusSnapshot(status: DaemonStatusSnapshot, scheduleRefresh: boolean): void {
    this.isPaused = status.is_paused;
    this.overview.renderStatus(status);

    let mode: "online" | "paused" | "offline" = "offline";
    let label = "Offline";
    if (status.daemon_connected) {
      if (status.is_paused) {
        mode = "paused";
        label = "Paused";
      } else {
        mode = "online";
        label = status.state.charAt(0).toUpperCase() + status.state.slice(1);
      }
    }
    this.setHeaderStatus(label, mode);

    const filesPill = document.getElementById("header-files-pill");
    if (filesPill) {
      filesPill.textContent = `${formatCount(status.indexed_files)} files`;
    }

    const pendingPill = document.getElementById("header-pending-pill");
    if (pendingPill) {
      pendingPill.classList.toggle("hidden", status.pending_changes <= 0);
      pendingPill.textContent = `${formatCount(status.pending_changes)} queued`;
    }

    const rescanButton = document.getElementById("btn-rescan");
    rescanButton?.classList.toggle("hidden", !status.daemon_connected);

    const pauseButton = document.getElementById("btn-pause-resume");
    if (pauseButton) {
      pauseButton.classList.toggle("hidden", !status.daemon_connected);
      pauseButton.textContent = status.is_paused ? "Resume" : "Pause";
    }

    if (scheduleRefresh && this.lastKnownGeneration >= 0 && status.index_generation !== this.lastKnownGeneration) {
      if (this.sseRefreshTimer !== null) {
        window.clearTimeout(this.sseRefreshTimer);
      }
      this.sseRefreshTimer = window.setTimeout(() => {
        this.sseRefreshTimer = null;
        void this.refreshActiveView();
      }, 400);
    }
    this.lastKnownGeneration = status.index_generation;
  }

  private setHeaderStatus(text: string, mode: "online" | "paused" | "offline"): void {
    const label = document.getElementById("daemon-state-text");
    if (label) {
      label.textContent = text;
    }
    const dot = document.getElementById("daemon-pulse-dot");
    if (dot) {
      dot.classList.remove("is-warning", "is-danger", "is-muted");
      if (mode === "paused") {
        dot.classList.add("is-warning");
      } else if (mode === "offline") {
        dot.classList.add("is-muted");
      }
    }
  }
}

/** Binds floating tooltip hover handlers on SVG elements carrying `data-tooltip`. */
function bindDataTooltips(tooltip: HTMLElement, root: ParentNode): void {
  const elements = root.querySelectorAll<SVGElement>("[data-tooltip]");
  for (const element of elements) {
    if (element.dataset["tooltipBound"] === "1") {
      continue;
    }
    element.dataset["tooltipBound"] = "1";
    element.addEventListener("mouseenter", (event: MouseEvent) => {
      tooltip.textContent = element.getAttribute("data-tooltip") ?? "";
      tooltip.classList.add("is-visible");
      positionTooltip(tooltip, event);
    });
    element.addEventListener("mousemove", (event: MouseEvent) => {
      positionTooltip(tooltip, event);
    });
    element.addEventListener("mouseleave", () => {
      tooltip.classList.remove("is-visible");
    });
  }
}

if (typeof document !== "undefined") {
  const boot = (): void => {
    const app = new FilefindApp();
    void app.start();
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", boot, { once: true });
  } else {
    boot();
  }
}

/**
 * Application entry point for the filefind local web dashboard.
 * Wires theme toggling, tab navigation, SVG hover tooltips, SSE live status updates,
 * and keyboard shortcuts across the Overview, Search, Explorer, and Metrics views.
 */

import { initChartHoverInteractions, initThemeToggle, positionTooltip } from "@cli-tools/web-theme";

import { formatCount, readRuntimeConfig } from "./api";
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
        const scope = root ?? document;
        initChartHoverInteractions(this.tooltip, scope);
        bindDataTooltips(this.tooltip, scope);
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
    initThemeToggle("filefind-theme", "theme-toggle");
    this.bindTabs();
    this.bindKeyboardShortcuts();

    const initialTab = parseTabFromHash(window.location.hash);
    // Load overview metadata first so volume selectors are populated on every tab.
    await this.overview.refresh(true).catch((error) => {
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
        button.classList.toggle("active", candidate === tab);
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
        await this.overview.refresh(true);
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
    const navBar = document.querySelector(".tab-nav");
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
        this.applyStatusSnapshot(snapshot);
      } catch {
        // Ignore malformed event payloads.
      }
    });
    source.addEventListener("error", () => {
      this.setHeaderStatus("Reconnecting…", "offline");
    });
  }

  private applyStatusSnapshot(status: DaemonStatusSnapshot): void {
    this.overview.renderStatus(status);

    let mode: "online" | "paused" | "offline" = "offline";
    let label = `Offline (${formatCount(status.indexed_files)} files)`;
    if (status.daemon_connected) {
      if (status.is_paused) {
        mode = "paused";
        label = `Paused · ${formatCount(status.indexed_files)} files`;
      } else {
        mode = "online";
        label = `${status.state} · ${formatCount(status.indexed_files)} files`;
      }
    }
    this.setHeaderStatus(label, mode);

    if (this.lastKnownGeneration >= 0 && status.index_generation !== this.lastKnownGeneration) {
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
    const labelElement = document.getElementById("daemon-status-label");
    if (labelElement) {
      labelElement.textContent = text;
    }
    const dot = document.getElementById("daemon-status-dot");
    if (dot) {
      dot.classList.remove("online", "paused", "offline");
      dot.classList.add(mode);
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

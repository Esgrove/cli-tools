/**
 * Shared browser UI helpers for cli-tools web interfaces.
 *
 * Provides light/dark theme toggling with localStorage persistence,
 * floating tooltip positioning, SVG chart hover readouts, panel view toggles,
 * and clipboard copy with a DOM fallback.
 */

/** Updates theme toggle button text and aria-label to reflect the active theme. */
export function syncThemeButtonLabel(buttonId = "btn-theme"): void {
  const button = document.getElementById(buttonId);
  if (!button) {
    return;
  }
  const isDark = document.documentElement.classList.contains("dark");
  button.textContent = isDark ? "Light Theme" : "Dark Theme";
  button.setAttribute("aria-label", isDark ? "Switch to light theme" : "Switch to dark theme");
}

/** Binds light/dark theme toggle persistence for a storage key and button element. */
export function initThemeToggle(storageKey: string, buttonId = "btn-theme"): void {
  document.getElementById(buttonId)?.addEventListener("click", () => {
    const nextDark = !document.documentElement.classList.contains("dark");
    document.documentElement.classList.toggle("dark", nextDark);
    try {
      localStorage.setItem(storageKey, nextDark ? "dark" : "light");
    } catch {
      // Ignore storage errors in restricted offline browser contexts.
    }
    syncThemeButtonLabel(buttonId);
  });
  syncThemeButtonLabel(buttonId);
}

/** Positions the floating tooltip near the pointer without clipping viewport bounds. */
export function positionTooltip(tooltip: HTMLElement, event: MouseEvent): void {
  const padding = 12;
  let left = event.clientX + padding;
  let top = event.clientY + padding;
  const rect = tooltip.getBoundingClientRect();
  if (left + rect.width > window.innerWidth - 8) {
    left = Math.max(8, event.clientX - rect.width - padding);
  }
  if (top + rect.height > window.innerHeight - 8) {
    top = Math.max(8, event.clientY - rect.height - padding);
  }
  tooltip.style.left = `${left}px`;
  tooltip.style.top = `${top}px`;
}

/** Binds hover column highlights, live focus readouts, and floating tooltips on Rust-rendered SVGs. */
export function initChartHoverInteractions(tooltip: HTMLElement, root: ParentNode = document): void {
  const panels = root.querySelectorAll<HTMLElement>("[data-chart-root]");
  for (const panel of panels) {
    if (panel.dataset.chartHoverBound === "1") {
      continue;
    }
    panel.dataset.chartHoverBound = "1";
    const readout = panel.querySelector<HTMLElement>("[data-chart-readout]");
    const defaultReadout = readout?.dataset.defaultReadout ?? readout?.textContent ?? "";
    const columns = Array.from(panel.querySelectorAll<SVGElement>("[data-chart-col]"));

    for (const column of columns) {
      column.addEventListener("mouseenter", (event: MouseEvent) => {
        for (const other of columns) {
          other.classList.toggle("is-active", other === column);
        }
        const info = column.getAttribute("data-chart-readout") ?? defaultReadout;
        if (readout) {
          readout.textContent = info;
        }
        tooltip.textContent = column.getAttribute("data-tooltip") ?? info;
        tooltip.classList.add("is-visible");
        positionTooltip(tooltip, event);
      });
      column.addEventListener("mousemove", (event: MouseEvent) => {
        positionTooltip(tooltip, event);
      });
      column.addEventListener("mouseleave", () => {
        column.classList.remove("is-active");
        if (readout) {
          readout.textContent = defaultReadout;
        }
        tooltip.classList.remove("is-visible");
      });
    }
  }
}

/** Binds view-switching buttons for pre-rendered panel tabs within `root`. */
export function initPanelToggles(root: ParentNode = document): void {
  const buttons = root.querySelectorAll<HTMLButtonElement>("[data-panel-toggle]");
  for (const button of buttons) {
    if (button.dataset.panelToggleBound === "1") {
      continue;
    }
    button.dataset.panelToggleBound = "1";
    button.addEventListener("click", () => {
      const group = button.dataset.panelToggle;
      const target = button.dataset.panelTarget;
      if (!group || !target) {
        return;
      }
      for (const sibling of root.querySelectorAll<HTMLButtonElement>(`[data-panel-toggle="${group}"]`)) {
        sibling.classList.toggle("is-active", sibling.dataset.panelTarget === target);
      }
      for (const view of root.querySelectorAll<HTMLElement>(`[data-panel-view="${group}"]`)) {
        view.classList.toggle("hidden", view.dataset.panelName !== target);
      }
    });
  }
}

/** Copies plain text to the system clipboard, falling back to a temporary textarea if needed. */
export async function copyToClipboard(text: string): Promise<boolean> {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to temporary textarea selection when Clipboard API is unavailable.
    }
  }

  const textarea = document.createElement("textarea");
  textarea.value = text;
  textarea.setAttribute("readonly", "true");
  textarea.style.position = "fixed";
  textarea.style.opacity = "0";
  document.body.appendChild(textarea);
  textarea.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    textarea.remove();
  }
}

/** Formats a byte count into a compact human-readable unit string (B, KB, MB, GB, TB). */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return "0 B";
  }
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  let value = bytes;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  const decimals = unitIndex === 0 ? 0 : value >= 100 ? 0 : value >= 10 ? 1 : 2;
  return `${value.toFixed(decimals)} ${units[unitIndex] ?? "B"}`;
}

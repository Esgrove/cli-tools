/**
 * Shared HTML fragments for the dashboard tables: file and directory icons,
 * entry type labels, and the inline share bars.
 */

import { escapeHtml, formatShareBps } from "./api";

const FOLDER_ICON =
  '<svg class="entry-icon entry-icon-dir" viewBox="0 0 24 24" aria-hidden="true"><path d="M3 6.5A1.5 1.5 0 0 1 4.5 5h4.6l2 2.2h8.4A1.5 1.5 0 0 1 21 8.7v9.8a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 18.5z"/></svg>';

const FILE_ICON =
  '<svg class="entry-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M6 3h8l4 4v14H6z"/><path d="M14 3v4h4"/></svg>';

/** Returns the folder or file icon for an index entry. */
export function entryIcon(isDirectory: boolean): string {
  return isDirectory ? FOLDER_ICON : FILE_ICON;
}

/** Returns the type label of an entry: "DIR" for directories, the upper case extension, or "FILE". */
export function entryTypeLabel(isDirectory: boolean, extension: string | null | undefined): string {
  if (isDirectory) {
    return "DIR";
  }
  const trimmed = (extension ?? "").trim();
  return trimmed.length > 0 ? trimmed.toUpperCase() : "FILE";
}

/** Returns the type tag markup of an entry, highlighted for directories. */
export function entryTypeTag(isDirectory: boolean, extension: string | null | undefined): string {
  const tagClass = isDirectory ? "kind-tag kind-tag-dir" : "kind-tag";
  return `<span class="${tagClass}">${escapeHtml(entryTypeLabel(isDirectory, extension))}</span>`;
}

/** Returns a horizontal share bar with its percentage label for a share in basis points. */
export function shareBar(shareBps: number, color = "hsl(var(--accent))"): string {
  const percent = Math.min(100, Math.max(0, shareBps / 100));
  return `
    <div class="share-cell">
      <div class="share-track"><div class="share-fill" style="width:${percent.toFixed(1)}%;background:${color}"></div></div>
      <span class="num">${formatShareBps(shareBps)}</span>
    </div>
  `;
}

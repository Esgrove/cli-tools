/**
 * HTTP API client helpers, query builders, and pure formatting/parsing utilities.
 */

import type { ActionMessageResponse, FileActionReport } from "./types";

const CSRF_HEADER = "X-Filefind-Token";

/** Reads a `<meta>` tag content attribute by name. */
function readMeta(name: string): string {
  return document.querySelector<HTMLMetaElement>(`meta[name="${name}"]`)?.content ?? "";
}

/** Reads runtime metadata injected into `<meta>` tags by the Askama HTML template. */
export function readRuntimeConfig(): {
  csrfToken: string;
  allowMutations: boolean;
  defaultPageSize: number;
} {
  const pageSize = Number.parseInt(readMeta("filefind-page-size"), 10);
  return {
    csrfToken: readMeta("filefind-csrf"),
    allowMutations: readMeta("filefind-allow-mutations") === "true",
    defaultPageSize: Number.isFinite(pageSize) && pageSize > 0 ? pageSize : 100,
  };
}

/** Executes a typed JSON GET request against the local filefind-web API. */
export async function apiGet<TResponse>(url: string, signal?: AbortSignal): Promise<TResponse> {
  const response = await fetch(url, {
    method: "GET",
    headers: { Accept: "application/json" },
    cache: "no-store",
    signal,
  });
  return parseJsonResponse<TResponse>(response);
}

/** Executes a typed CSRF-protected JSON POST request against the local filefind-web API. */
export async function apiPost<TResponse>(url: string, csrfToken: string, body?: unknown): Promise<TResponse> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    [CSRF_HEADER]: csrfToken,
  };
  let payload: string | undefined;
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    payload = JSON.stringify(body);
  }
  const response = await fetch(url, {
    method: "POST",
    headers,
    body: payload,
  });
  return parseJsonResponse<TResponse>(response);
}

/** Parses JSON or extracts the structured `{ error }` message on non-2xx responses. */
async function parseJsonResponse<TResponse>(response: Response): Promise<TResponse> {
  const text = await response.text();
  let parsed: unknown = null;
  if (text.length > 0) {
    try {
      parsed = JSON.parse(text);
    } catch {
      if (!response.ok) {
        throw new Error(`Request failed (${response.status}): ${text}`);
      }
      throw new Error("Server returned invalid JSON");
    }
  }
  if (!response.ok) {
    const errorMessage =
      typeof parsed === "object" &&
      parsed !== null &&
      "error" in parsed &&
      typeof (parsed as { error: unknown }).error === "string"
        ? (parsed as { error: string }).error
        : `Request failed with status ${response.status}`;
    throw new Error(errorMessage);
  }
  return parsed as TResponse;
}

/** Reveals an indexed path in the operating system's native file manager. */
export function revealPath(csrfToken: string, path: string): Promise<ActionMessageResponse> {
  return apiPost<ActionMessageResponse>("/api/files/reveal", csrfToken, { path });
}

/** Moves indexed paths to the operating system trash. */
export function trashPaths(csrfToken: string, paths: string[]): Promise<FileActionReport> {
  return apiPost<FileActionReport>("/api/files/trash", csrfToken, { paths });
}

/** Moves indexed paths into `destinationDir`. */
export function movePaths(
  csrfToken: string,
  paths: string[],
  destinationDir: string,
  overwrite: boolean,
): Promise<FileActionReport> {
  return apiPost<FileActionReport>("/api/files/move", csrfToken, {
    paths,
    destination_dir: destinationDir,
    overwrite,
  });
}

/** Parses a human-readable file size input (for example `10MB`, `1.5 GB`, `512k`, or plain bytes). */
export function parseSizeInput(raw: string): number | null {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return null;
  }
  const match = /^(\d+(?:\.\d+)?)\s*(b|kb|k|mb|m|gb|g|tb|t)?$/i.exec(trimmed);
  if (!match) {
    return null;
  }
  const amount = Number.parseFloat(match[1] ?? "");
  if (!Number.isFinite(amount) || amount < 0) {
    return null;
  }
  const unit = (match[2] ?? "b").toLowerCase();
  let multiplier = 1;
  if (unit === "k" || unit === "kb") {
    multiplier = 1024;
  } else if (unit === "m" || unit === "mb") {
    multiplier = 1024 ** 2;
  } else if (unit === "g" || unit === "gb") {
    multiplier = 1024 ** 3;
  } else if (unit === "t" || unit === "tb") {
    multiplier = 1024 ** 4;
  }
  return Math.round(amount * multiplier);
}

/** Formats an integer count with locale grouping. */
export function formatCount(value: number): string {
  if (!Number.isFinite(value)) {
    return "0";
  }
  return Math.trunc(value).toLocaleString("en-US");
}

/** Formats basis points (0..10000) as a percentage with one decimal place. */
export function formatShareBps(bps: number): string {
  return `${(bps / 100).toFixed(1)}%`;
}

/** Formats a Unix timestamp in seconds as `YYYY-MM-DD HH:MM`. */
export function formatTimestamp(unixSeconds: number | null): string {
  if (unixSeconds === null || !Number.isFinite(unixSeconds)) {
    return "—";
  }
  const date = new Date(unixSeconds * 1000);
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  return `${year}-${month}-${day} ${hours}:${minutes}`;
}

/** Formats daemon uptime seconds into a concise human string (`2d 4h 15m` or `3m 12s`). */
export function formatUptime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) {
    return "0s";
  }
  const total = Math.floor(seconds);
  const days = Math.floor(total / 86_400);
  const hours = Math.floor((total % 86_400) / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  if (days > 0) {
    return `${days}d ${hours}h ${minutes}m`;
  }
  if (hours > 0) {
    return `${hours}h ${minutes}m`;
  }
  if (minutes > 0) {
    return `${minutes}m ${secs}s`;
  }
  return `${secs}s`;
}

/** Escapes HTML special characters for safe string interpolation into table markup. */
export function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/** Builds a URL query string from non-empty key-value entries. */
export function buildQueryString(params: Record<string, string | number | boolean | null | undefined>): string {
  const searchParams = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined || value === null || value === "") {
      continue;
    }
    searchParams.set(key, String(value));
  }
  const encoded = searchParams.toString();
  return encoded.length > 0 ? `?${encoded}` : "";
}

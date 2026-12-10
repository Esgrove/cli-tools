import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import {
  buildQueryString,
  escapeHtml,
  formatCount,
  formatShareBps,
  formatTimestamp,
  formatUptime,
  parseSizeInput,
} from "../src/api";
import { parseTabFromHash } from "../src/main";
import { computePaginationState, csvEscape, extractParentPath } from "../src/views/search";

describe("parseSizeInput", () => {
  test("parses plain bytes and IEC suffixes", () => {
    expect(parseSizeInput("")).toBeNull();
    expect(parseSizeInput("1024")).toBe(1024);
    expect(parseSizeInput("10kb")).toBe(10 * 1024);
    expect(parseSizeInput("2.5 MB")).toBe(Math.round(2.5 * 1024 * 1024));
    expect(parseSizeInput("1G")).toBe(1024 ** 3);
    expect(parseSizeInput("not-a-size")).toBeNull();
  });
});

describe("formatters", () => {
  test("formats counts, shares, uptime, and timestamps", () => {
    expect(formatCount(12_345)).toBe("12,345");
    expect(formatShareBps(2540)).toBe("25.4%");
    expect(formatUptime(42)).toBe("42s");
    expect(formatUptime(125)).toBe("2m 5s");
    expect(formatUptime(90_061)).toBe("1d 1h 1m");
    expect(formatTimestamp(null)).toBe("—");
  });

  test("escapes HTML and CSV values safely", () => {
    expect(escapeHtml(`<script>"a"&'b'</script>`)).toBe("&lt;script&gt;&quot;a&quot;&amp;&#39;b&#39;&lt;/script&gt;");
    expect(csvEscape("plain.txt")).toBe("plain.txt");
    expect(csvEscape(`a, "b"`)).toBe(`"a, ""b"""`);
  });
});

describe("URL and path helpers", () => {
  test("builds query strings omitting empty values", () => {
    expect(buildQueryString({ q: "video", volume_id: null, page: 0, ext: "" })).toBe("?q=video&page=0");
    expect(buildQueryString({ a: "", b: undefined })).toBe("");
  });

  test("extracts parent paths for Unix and Windows paths", () => {
    expect(extractParentPath("/Users/demo/Movies/clip.mkv")).toBe("/Users/demo/Movies");
    expect(extractParentPath("D:\\Media\\clip.mkv")).toBe("D:\\Media");
  });

  test("parses valid hash routes and defaults unknown ones to overview", () => {
    expect(parseTabFromHash("#search")).toBe("search");
    expect(parseTabFromHash("#EXPLORER")).toBe("explorer");
    expect(parseTabFromHash("#unknown")).toBe("overview");
  });
});

describe("computePaginationState", () => {
  test("maps 0-based Rust API pages to 1-based UI labels for 0, 1, 100, and 101 matches", () => {
    expect(computePaginationState(0, 100, 0)).toEqual({
      zeroBasedPage: 0,
      displayPage: 1,
      totalPages: 1,
      canPrev: false,
      canNext: false,
    });
    expect(computePaginationState(0, 100, 1)).toEqual({
      zeroBasedPage: 0,
      displayPage: 1,
      totalPages: 1,
      canPrev: false,
      canNext: false,
    });
    expect(computePaginationState(0, 100, 100)).toEqual({
      zeroBasedPage: 0,
      displayPage: 1,
      totalPages: 1,
      canPrev: false,
      canNext: false,
    });
    expect(computePaginationState(0, 100, 101)).toEqual({
      zeroBasedPage: 0,
      displayPage: 1,
      totalPages: 2,
      canPrev: false,
      canNext: true,
    });
    expect(computePaginationState(1, 100, 101)).toEqual({
      zeroBasedPage: 1,
      displayPage: 2,
      totalPages: 2,
      canPrev: true,
      canNext: false,
    });
  });
});

describe("template and controller DOM selector contract", () => {
  test("every static element ID referenced by controllers exists in index.html", () => {
    const webDir = resolve(import.meta.dir, "..");
    const templateHtml = readFileSync(resolve(webDir, "../templates/index.html"), "utf8");
    const templateIds = new Set<string>();
    for (const match of templateHtml.matchAll(/\bid="([^"]+)"/g)) {
      if (match[1]) {
        templateIds.add(match[1]);
      }
    }

    const controllerFiles = [
      "src/main.ts",
      "src/modal.ts",
      "src/views/overview.ts",
      "src/views/search.ts",
      "src/views/explorer.ts",
      "src/views/metrics.ts",
    ];
    // IDs dynamically injected inside modal bodyHtml at runtime.
    const dynamicIds = new Set(["modal-dest-input", "modal-overwrite-input"]);
    const missing: string[] = [];

    for (const relPath of controllerFiles) {
      const source = readFileSync(resolve(webDir, relPath), "utf8");
      for (const match of source.matchAll(/getElementById\("([^"]+)"\)/g)) {
        const id = match[1];
        if (id && !dynamicIds.has(id) && !templateIds.has(id)) {
          missing.push(`${relPath}: #${id}`);
        }
      }
      for (const match of source.matchAll(/querySelector(?:All)?(?:<[^>]+>)?\("#([a-z0-9_-]+)/g)) {
        const id = match[1];
        if (id && !dynamicIds.has(id) && !templateIds.has(id)) {
          missing.push(`${relPath}: #${id}`);
        }
      }
    }

    expect(missing).toEqual([]);
  });

  test("built app.js is classic-script compatible with <script defer> (no top-level export)", () => {
    const webDir = resolve(import.meta.dir, "..");
    const bundle = readFileSync(resolve(webDir, "../assets/app.js"), "utf8");
    expect(bundle.length).toBeGreaterThan(0);
    expect(/\bexport\s*\{/.test(bundle)).toBe(false);
  });

  test("SVG chart click selectors match data attributes emitted by charts.rs", () => {
    const webDir = resolve(import.meta.dir, "..");
    const chartsSource = readFileSync(resolve(webDir, "../src/charts.rs"), "utf8");
    const overviewSource = readFileSync(resolve(webDir, "src/views/overview.ts"), "utf8");
    const metricsSource = readFileSync(resolve(webDir, "src/views/metrics.ts"), "utf8");

    const emittedAttrs = new Set<string>();
    for (const match of chartsSource.matchAll(/data_attribute:\s*Some\(\("(data-[a-z-]+)"/g)) {
      if (match[1]) {
        emittedAttrs.add(match[1]);
      }
    }

    expect(emittedAttrs.has("data-volume-id")).toBe(true);
    expect(emittedAttrs.has("data-category")).toBe(true);
    expect(emittedAttrs.has("data-extension")).toBe(true);

    // Controllers must query the emitted attributes rather than non-existent data-key.
    expect(overviewSource.includes("[data-key]")).toBe(false);
    expect(metricsSource.includes("[data-key]")).toBe(false);
    expect(overviewSource.includes("[data-category]")).toBe(true);
    expect(overviewSource.includes("[data-volume-id]")).toBe(true);
    expect(metricsSource.includes("[data-category]")).toBe(true);
    expect(metricsSource.includes("[data-extension]")).toBe(true);
  });
});

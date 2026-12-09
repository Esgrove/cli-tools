/**
 * Unit tests for @cli-tools/web-theme helpers and generated theme stylesheet.
 */

import { describe, expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";

import { formatBytes } from "../src/index";

describe("formatBytes", () => {
  test("formats zero and byte values without decimals", () => {
    expect(formatBytes(0)).toBe("0 B");
    expect(formatBytes(-10)).toBe("0 B");
    expect(formatBytes(512)).toBe("512 B");
  });

  test("scales through binary size units", () => {
    expect(formatBytes(1024)).toBe("1.00 KB");
    expect(formatBytes(15 * 1024 * 1024)).toBe("15.0 MB");
    expect(formatBytes(250 * 1024 * 1024 * 1024)).toBe("250 GB");
  });
});

describe("theme stylesheet bundle", () => {
  test("contains both light and dark tokens and shared components", async () => {
    const cssPath = resolve(import.meta.dir, "../../assets/theme.css");
    const css = await readFile(cssPath, "utf8");
    expect(css).toContain(":root {");
    expect(css).toContain(".dark {");
    expect(css).toContain("--tone-accent-fg:");
    expect(css).toContain(".kpi-grid");
    expect(css).toContain(".modal-dialog");
  });
});

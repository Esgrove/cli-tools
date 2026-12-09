import { describe, expect, test } from "bun:test";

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
import { csvEscape, extractParentPath } from "../src/views/search";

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
    expect(buildQueryString({ q: "video", volume_id: null, page: 2, ext: "" })).toBe("?q=video&page=2");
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

/**
 * Real headless browser smoke test against a live Rust `filefind-web` HTTP server.
 *
 * Launches Chrome/Chromium with DevTools Protocol (CDP), loads the server URL,
 * verifies zero startup/runtime exceptions, exercises Overview, Search
 * (1 and 101 matches at page size 100 with first/next/previous paging), Explorer navigation, and Metrics.
 *
 * Usage: bun run crates/filefind-web/web/tests/browser_smoke.ts <http://127.0.0.1:PORT>
 */

import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

interface CdpMessage {
  id?: number;
  method?: string;
  params?: Record<string, unknown>;
  result?: Record<string, unknown>;
  error?: { message: string };
}

class CdpClient {
  private readonly socket: WebSocket;
  private nextId = 1;
  private readonly pending = new Map<
    number,
    { resolve: (value: Record<string, unknown>) => void; reject: (error: Error) => void }
  >();
  readonly pageErrors: string[] = [];

  private constructor(socket: WebSocket) {
    this.socket = socket;
    socket.addEventListener("message", (event) => {
      const parsed = JSON.parse(String(event.data)) as CdpMessage;
      if (parsed.id !== undefined) {
        const waiter = this.pending.get(parsed.id);
        if (waiter) {
          this.pending.delete(parsed.id);
          if (parsed.error) {
            waiter.reject(new Error(parsed.error.message));
          } else {
            waiter.resolve(parsed.result ?? {});
          }
        }
        return;
      }
      if (parsed.method === "Runtime.exceptionThrown") {
        const details = parsed.params?.["exceptionDetails"] as { text?: string; exception?: { description?: string } };
        this.pageErrors.push(details?.exception?.description ?? details?.text ?? "Unknown JS exception");
      } else if (parsed.method === "Log.entryAdded") {
        const entry = parsed.params?.["entry"] as { level?: string; text?: string; url?: string };
        if (entry?.level === "error") {
          const urlPart = entry.url ? ` (${entry.url})` : "";
          this.pageErrors.push(`Log error: ${entry.text ?? "unknown"}${urlPart}`);
        }
      }
    });
  }

  static connect(wsUrl: string): Promise<CdpClient> {
    return new Promise((resolve, reject) => {
      const socket = new WebSocket(wsUrl);
      socket.addEventListener("open", () => resolve(new CdpClient(socket)), { once: true });
      socket.addEventListener("error", () => reject(new Error(`Failed to open CDP WebSocket: ${wsUrl}`)), {
        once: true,
      });
    });
  }

  send(method: string, params: Record<string, unknown> = {}): Promise<Record<string, unknown>> {
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.socket.send(JSON.stringify({ id, method, params }));
    });
  }

  async evalJson<TValue>(expression: string): Promise<TValue> {
    const result = await this.send("Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    const exception = result["exceptionDetails"] as { text?: string; exception?: { description?: string } } | undefined;
    if (exception) {
      throw new Error(`Eval exception: ${exception.exception?.description ?? exception.text ?? "unknown"}`);
    }
    const remote = result["result"] as { value?: TValue } | undefined;
    return remote?.value as TValue;
  }

  async waitFor(expression: string, description: string, timeoutMs = 8000): Promise<void> {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const ready = await this.evalJson<boolean>(`Boolean(${expression})`);
      if (ready) {
        return;
      }
      await Bun.sleep(50);
    }
    throw new Error(`Timed out waiting for: ${description}`);
  }

  close(): void {
    this.socket.close();
  }
}

function findChromeBinary(): string | null {
  const candidates = [
    process.env["CHROME_BIN"],
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ];
  for (const candidate of candidates) {
    if (candidate && existsSync(candidate)) {
      return candidate;
    }
  }
  return null;
}

function assertEqual<TValue>(actual: TValue, expected: TValue, label: string): void {
  if (actual !== expected) {
    throw new Error(`${label}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

async function runSmoke(serverUrl: string): Promise<void> {
  const chromeBinary = findChromeBinary();
  if (!chromeBinary) {
    throw new Error("No Chrome/Chromium binary found for browser smoke test");
  }

  const profileDir = mkdtempSync(join(tmpdir(), "filefind-web-chrome-"));
  const chrome = Bun.spawn(
    [
      chromeBinary,
      "--headless=new",
      "--disable-gpu",
      "--no-sandbox",
      "--no-first-run",
      "--no-default-browser-check",
      `--user-data-dir=${profileDir}`,
      "--remote-debugging-port=0",
      "about:blank",
    ],
    { stdout: "pipe", stderr: "pipe" },
  );

  try {
    // Wait for Chrome to print `DevTools listening on ws://...` on stderr.
    const stderrReader = chrome.stderr.getReader();
    const decoder = new TextDecoder();
    let stderrText = "";
    let browserWsUrl: string | null = null;
    const startDeadline = Date.now() + 10_000;
    while (Date.now() < startDeadline) {
      const chunk = await stderrReader.read();
      if (chunk.done) {
        break;
      }
      stderrText += decoder.decode(chunk.value, { stream: true });
      const match = /DevTools listening on (ws:\/\/\S+)/.exec(stderrText);
      if (match?.[1]) {
        browserWsUrl = match[1];
        break;
      }
    }
    stderrReader.releaseLock();
    if (!browserWsUrl) {
      throw new Error(`Chrome did not expose DevTools endpoint. stderr:\n${stderrText}`);
    }

    const debugPortMatch = /ws:\/\/[^:]+:(\d+)\//.exec(browserWsUrl);
    if (!debugPortMatch?.[1]) {
      throw new Error(`Unable to parse Chrome debug port from ${browserWsUrl}`);
    }
    const listResp = await fetch(`http://127.0.0.1:${debugPortMatch[1]}/json/list`);
    const targets = (await listResp.json()) as Array<{ type: string; webSocketDebuggerUrl?: string }>;
    const pageTarget = targets.find((target) => target.type === "page" && target.webSocketDebuggerUrl);
    if (!pageTarget?.webSocketDebuggerUrl) {
      throw new Error("No inspectable Chrome page target found");
    }

    const cdp = await CdpClient.connect(pageTarget.webSocketDebuggerUrl);
    try {
      await cdp.send("Page.enable");
      await cdp.send("Runtime.enable");
      await cdp.send("Log.enable");
      await cdp.send("Page.navigate", { url: `${serverUrl}/` });

      // 1. Overview loads with KPIs, volumes table, and SVG charts.
      await cdp.waitFor(
        `document.querySelectorAll('#overview-kpis .kpi-tile').length === 4 && document.querySelectorAll('#overview-volumes-table tbody tr').length >= 1`,
        "Overview KPIs and volumes rendered",
      );

      // 2. Click Search tab -> #view-search visible and .is-active updated.
      await cdp.evalJson<void>(`document.querySelector('.tab-btn[data-tab="search"]').click()`);
      await cdp.waitFor(
        `!document.getElementById('view-search').classList.contains('hidden') && document.querySelector('.tab-btn[data-tab="search"]').classList.contains('is-active')`,
        "Search tab active",
      );

      // 3. Search for 1 match (`solo_needle`) at page size 100 -> 1 row, Page 1 of 1, Prev/Next disabled.
      await cdp.evalJson<void>(`(() => {
        const input = document.getElementById('search-query');
        input.value = 'solo_needle';
        input.dispatchEvent(new Event('input', { bubbles: true }));
      })()`);
      await cdp.waitFor(
        `document.querySelectorAll('#search-results-table tbody tr').length === 1 && document.getElementById('search-results-table').textContent.includes('solo_needle.pdf')`,
        "Single search match rendered",
      );
      const singleState = await cdp.evalJson<{ pageInfo: string; prevDisabled: boolean; nextDisabled: boolean }>(
        `({
          pageInfo: document.getElementById('search-page-info').textContent,
          prevDisabled: document.getElementById('btn-search-prev').disabled,
          nextDisabled: document.getElementById('btn-search-next').disabled,
        })`,
      );
      if (!singleState.pageInfo.includes("Page 1 of 1")) {
        throw new Error(`Unexpected single-match pageInfo: ${singleState.pageInfo}`);
      }
      assertEqual(singleState.prevDisabled, true, "single-match prev disabled");
      assertEqual(singleState.nextDisabled, true, "single-match next disabled");

      // 4. Search for 101 matches (`batch_`) at page size 100 -> 100 rows on Page 1 of 2, Next enabled.
      await cdp.evalJson<void>(`(() => {
        const input = document.getElementById('search-query');
        input.value = 'batch_';
        input.dispatchEvent(new Event('input', { bubbles: true }));
      })()`);
      await cdp.waitFor(
        `document.querySelectorAll('#search-results-table tbody tr').length === 100 && document.getElementById('search-page-info').textContent.includes('Page 1 of 2')`,
        "First page of 101 matches rendered",
      );
      const page1State = await cdp.evalJson<{ prevDisabled: boolean; nextDisabled: boolean }>(
        `({
          prevDisabled: document.getElementById('btn-search-prev').disabled,
          nextDisabled: document.getElementById('btn-search-next').disabled,
        })`,
      );
      assertEqual(page1State.prevDisabled, true, "page 1 prev disabled");
      assertEqual(page1State.nextDisabled, false, "page 1 next enabled");

      // 5. Click Next -> 1 row on Page 2 of 2, Prev enabled, Next disabled.
      await cdp.evalJson<void>(`document.getElementById('btn-search-next').click()`);
      await cdp.waitFor(
        `document.querySelectorAll('#search-results-table tbody tr').length === 1 && document.getElementById('search-page-info').textContent.includes('Page 2 of 2')`,
        "Second (last) page of 101 matches rendered",
      );
      const page2State = await cdp.evalJson<{ prevDisabled: boolean; nextDisabled: boolean }>(
        `({
          prevDisabled: document.getElementById('btn-search-prev').disabled,
          nextDisabled: document.getElementById('btn-search-next').disabled,
        })`,
      );
      assertEqual(page2State.prevDisabled, false, "page 2 prev enabled");
      assertEqual(page2State.nextDisabled, true, "page 2 next disabled");

      // 6. Click Previous -> back to 100 rows on Page 1 of 2.
      await cdp.evalJson<void>(`document.getElementById('btn-search-prev').click()`);
      await cdp.waitFor(
        `document.querySelectorAll('#search-results-table tbody tr').length === 100 && document.getElementById('search-page-info').textContent.includes('Page 1 of 2')`,
        "Returned to page 1 of 101 matches",
      );

      // 7. Click Explorer tab and drill down into a real directory.
      await cdp.evalJson<void>(`document.querySelector('.tab-btn[data-tab="explorer"]').click()`);
      await cdp.waitFor(
        `!document.getElementById('view-explorer').classList.contains('hidden') && document.querySelectorAll('#explorer-table tbody tr').length >= 1`,
        "Explorer root rows rendered",
      );
      await cdp.evalJson<void>(`document.querySelector('#explorer-table [data-action="open-dir"]').click()`);
      await cdp.waitFor(
        `document.querySelectorAll('#explorer-breadcrumbs .breadcrumb-btn').length >= 2`,
        "Explorer drilled into directory",
      );

      // 8. Click Metrics tab and toggle metric mode.
      await cdp.evalJson<void>(`document.querySelector('.tab-btn[data-tab="metrics"]').click()`);
      await cdp.waitFor(
        `!document.getElementById('view-metrics').classList.contains('hidden') && document.querySelector('#metrics-extensions-chart svg') !== null`,
        "Metrics charts rendered",
      );
      await cdp.evalJson<void>(`document.querySelector('#metrics-metric-toggle button[data-metric="count"]').click()`);
      await cdp.waitFor(
        `document.querySelector('#metrics-metric-toggle button[data-metric="count"]').classList.contains('is-active')`,
        "Metrics toggle updated",
      );

      // 9. Click an extension bar in Metrics -> drills down into Search filtered by that extension.
      await cdp.evalJson<void>(
        `document.querySelector('#metrics-extensions-chart [data-extension]').dispatchEvent(new MouseEvent('click', { bubbles: true }))`,
      );
      await cdp.waitFor(
        `!document.getElementById('view-search').classList.contains('hidden') && document.getElementById('search-extensions').value.length > 0`,
        "Metrics extension chart click drilled down into Search",
      );

      if (cdp.pageErrors.length > 0) {
        throw new Error(`Browser recorded ${cdp.pageErrors.length} error(s):\n${cdp.pageErrors.join("\n")}`);
      }
      console.log("Browser smoke test passed with 0 errors.");
    } finally {
      cdp.close();
    }
  } finally {
    chrome.kill();
    await chrome.exited;
    rmSync(profileDir, { recursive: true, force: true });
  }
}

const serverUrl = process.argv[2];
if (!serverUrl) {
  console.error("Usage: bun run browser_smoke.ts <http://127.0.0.1:PORT>");
  process.exit(1);
}

await runSmoke(serverUrl);

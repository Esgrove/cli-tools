/**
 * Builds the visaparse offline HTML report browser bundle and CSS into src/html_report/.
 *
 * Uses Bun's native bundler for TypeScript with an optional --watch loop
 * and copies report.css so the Rust crate embeds up-to-date assets via include_str!.
 */

import { copyFile, mkdir } from "node:fs/promises";
import { watch } from "node:fs";
import { dirname, resolve } from "node:path";

const rootDirectory = resolve(import.meta.dir, "..");
const outputDirectory = resolve(rootDirectory, "../src/html_report");
const entryFile = resolve(rootDirectory, "src/main.ts");
const cssSource = resolve(rootDirectory, "src/styles/report.css");
const cssDestination = resolve(outputDirectory, "style.css");

/** Runs one clean Bun browser bundle pass and copies report.css into outputDirectory. */
async function buildOnce(): Promise<boolean> {
  await mkdir(outputDirectory, { recursive: true });
  const result = await Bun.build({
    entrypoints: [entryFile],
    outdir: outputDirectory,
    naming: "app.js",
    target: "browser",
    minify: true,
    sourcemap: "none",
  });
  if (!result.success) {
    for (const log of result.logs) {
      console.error(log);
    }
    return false;
  }
  await copyFile(cssSource, cssDestination);
  console.log(`Built ${resolve(outputDirectory, "app.js")} and ${cssDestination}`);
  return true;
}

/** Runs the build entrypoint and optionally watches src/ for changes. */
async function runBuild(): Promise<void> {
  const watchMode = process.argv.includes("--watch");
  const ok = await buildOnce();
  if (!ok && !watchMode) {
    process.exit(1);
  }
  if (!watchMode) {
    return;
  }
  const sourceDirectory = dirname(entryFile);
  console.log(`Watching ${sourceDirectory} for changes...`);
  let timer: ReturnType<typeof setTimeout> | null = null;
  watch(sourceDirectory, { recursive: true }, () => {
    if (timer) {
      clearTimeout(timer);
    }
    timer = setTimeout(() => {
      void buildOnce();
    }, 80);
  });
}

await runBuild();

/**
 * Builds the shared theme CSS bundle into crates/web/assets/theme.css.
 *
 * Concatenates tokens.css and components.css so cli-tools-web embeds the
 * compiled stylesheet with include_str!.
 */

import { mkdir, readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";

const packageDirectory = resolve(import.meta.dir, "..");
const assetsDirectory = resolve(packageDirectory, "../assets");
const tokensPath = resolve(packageDirectory, "src/tokens.css");
const componentsPath = resolve(packageDirectory, "src/components.css");
const outputPath = resolve(assetsDirectory, "theme.css");

/** Concatenates tokens.css and components.css into crates/web/assets/theme.css. */
async function buildThemeCss(): Promise<void> {
  await mkdir(assetsDirectory, { recursive: true });
  const [tokens, components] = await Promise.all([readFile(tokensPath, "utf8"), readFile(componentsPath, "utf8")]);
  const combined = `${tokens.trimEnd()}\n\n${components.trimEnd()}\n`;
  await writeFile(outputPath, combined, "utf8");
  console.log(`Built ${outputPath}`);
}

await buildThemeCss();

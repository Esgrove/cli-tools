/**
 * Workspace task runner for cli-tools web packages.
 *
 * Installs the locked dependencies first, formats with bun fmt from crates/web where its bunfig.toml applies,
 * runs oxlint from the workspace crates/ directory so target paths never contain ".." segments,
 * and fans out build, typecheck, and test across packages.
 */

import { existsSync } from "node:fs";
import { resolve } from "node:path";

const webRoot = resolve(import.meta.dir, "..");
const cratesRoot = resolve(webRoot, "..");
const binDirectory = resolve(webRoot, "node_modules/.bin");

interface WebPackageSpec {
  /** Package directory path relative to crates/. */
  relativeDirectory: string;
  /** Subdirectories checked by bun fmt and oxlint relative to the package directory. */
  sourceDirectories: string[];
  /** Whether the package has a build script. */
  hasBuild: boolean;
}

const packages: WebPackageSpec[] = [
  {
    relativeDirectory: "web/theme",
    sourceDirectories: ["src", "tests", "scripts"],
    hasBuild: true,
  },
  {
    relativeDirectory: "visaparse/web",
    sourceDirectories: ["src", "tests", "scripts"],
    hasBuild: true,
  },
  {
    relativeDirectory: "filefind-web/web",
    sourceDirectories: ["src", "tests", "scripts"],
    hasBuild: true,
  },
];

/** Returns the packages whose directory exists in the workspace. */
function activePackages(): WebPackageSpec[] {
  return packages.filter((pkg) => existsSync(resolve(cratesRoot, pkg.relativeDirectory, "package.json")));
}

/** Spawns a child command synchronously, inheriting stdio, and exits non-zero on failure. */
function runCommand(command: string[], cwd: string): void {
  const result = Bun.spawnSync(command, {
    cwd,
    stdout: "inherit",
    stderr: "inherit",
    stdin: "inherit",
  });
  if (result.exitCode !== 0) {
    process.exit(result.exitCode);
  }
}

/** Collects all source directories relative to crates/ for formatting and linting. */
function collectTargetPaths(): string[] {
  const paths: string[] = ["web/scripts"];
  for (const pkg of activePackages()) {
    for (const sub of pkg.sourceDirectories) {
      const fullPath = resolve(cratesRoot, pkg.relativeDirectory, sub);
      if (existsSync(fullPath)) {
        paths.push(`${pkg.relativeDirectory}/${sub}`);
      }
    }
  }
  return paths;
}

/** Installs the dependencies locked in crates/web/bun.lock, which takes a fraction of a second when they are current. */
function installDependencies(): void {
  runCommand([process.execPath, "install", "--frozen-lockfile", "--silent"], webRoot);
}

/** Resolves a local binary from crates/web/node_modules/.bin/. */
function localBinary(name: string): string {
  const executable = process.platform === "win32" ? `${name}.exe` : name;
  const candidate = resolve(binDirectory, executable);
  return existsSync(candidate) ? candidate : name;
}

const mode = process.argv[2] ?? "";

installDependencies();

if (mode === "format" || mode === "format:check") {
  const targets = collectTargetPaths().map((path) => `../${path}`);
  const args = [process.execPath, "fmt"];
  if (mode === "format:check") {
    args.push("--check");
  }
  args.push(...targets);
  runCommand(args, webRoot);
} else if (mode === "lint") {
  const targets = collectTargetPaths();
  const args = [localBinary("oxlint"), "--config", "web/.oxlintrc.json", ...targets];
  runCommand(args, cratesRoot);
} else if (mode === "build") {
  for (const pkg of activePackages()) {
    if (pkg.hasBuild) {
      runCommand(["bun", "run", "build"], resolve(cratesRoot, pkg.relativeDirectory));
    }
  }
} else if (mode === "typecheck") {
  for (const pkg of activePackages()) {
    runCommand(["bun", "run", "typecheck"], resolve(cratesRoot, pkg.relativeDirectory));
  }
} else if (mode === "test") {
  const testDirs: string[] = [];
  for (const pkg of activePackages()) {
    const testsDir = resolve(cratesRoot, pkg.relativeDirectory, "tests");
    if (existsSync(testsDir)) {
      testDirs.push(`${pkg.relativeDirectory}/tests`);
    }
  }
  if (testDirs.length > 0) {
    runCommand(["bun", "test", ...testDirs], cratesRoot);
  }
} else {
  console.error(`Unknown mode: ${mode}`);
  process.exit(2);
}

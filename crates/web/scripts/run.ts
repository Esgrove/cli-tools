/**
 * Workspace task runner for cli-tools web packages.
 *
 * Checks for the minimum Bun version and installs the locked dependencies first,
 * runs bun fmt and bun lint from crates/web where its bunfig.toml applies,
 * and fans out build, typecheck, and test across packages.
 */

import { existsSync } from "node:fs";
import { relative, resolve } from "node:path";

/** The oldest Bun release with the built-in bun fmt formatter and bun lint linter. */
const MINIMUM_BUN_VERSION = "1.5.0";

const webRoot = resolve(import.meta.dir, "..");
const cratesRoot = resolve(webRoot, "..");

interface WebPackageSpec {
  /** Package directory path relative to crates/. */
  relativeDirectory: string;
  /** Subdirectories checked by bun fmt and bun lint relative to the package directory. */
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

/** Collects all source directories relative to crates/web/ for formatting and linting. */
function collectTargetPaths(): string[] {
  const paths: string[] = ["scripts"];
  for (const pkg of activePackages()) {
    for (const sub of pkg.sourceDirectories) {
      const fullPath = resolve(cratesRoot, pkg.relativeDirectory, sub);
      if (existsSync(fullPath)) {
        paths.push(relative(webRoot, fullPath));
      }
    }
  }
  return paths;
}

/** Exits with an error when the running Bun is older than the minimum version. */
function requireMinimumBunVersion(): void {
  if (!Bun.semver.satisfies(Bun.version, `>=${MINIMUM_BUN_VERSION}`)) {
    console.error(`Bun ${MINIMUM_BUN_VERSION} or newer is required, found ${Bun.version}. Update it with: bun upgrade`);
    process.exit(1);
  }
}

/** Installs the dependencies locked in crates/web/bun.lock, which takes a fraction of a second when they are current. */
function installDependencies(): void {
  runCommand([process.execPath, "install", "--frozen-lockfile", "--silent"], webRoot);
}

const mode = process.argv[2] ?? "";

requireMinimumBunVersion();
installDependencies();

if (mode === "format" || mode === "format:check") {
  const args = [process.execPath, "fmt", "--no-script"];
  if (mode === "format:check") {
    args.push("--check");
  }
  args.push(...collectTargetPaths());
  runCommand(args, webRoot);
} else if (mode === "lint") {
  runCommand([process.execPath, "lint", "--no-script", ...collectTargetPaths()], webRoot);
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

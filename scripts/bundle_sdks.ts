#!/usr/bin/env -S deno run -A
/**
 * Install all Provider SDKs into `vendor/` for a deterministic distribution
 * build and license audit. `deno desktop` embeds the same pinned npm graph
 * from deno.lock; vendor/ is not passed as a second module graph because that
 * would duplicate packages and break npm package-relative resolution.
 *
 * ADR-0008: ship ALL Provider SDKs with the binary. The GitHub Copilot CLI
 * (auto-bundled as `@github/copilot` by `@github/copilot-sdk`) must be
 * redistributed UNMODIFIED with LICENSE.md / copyright notices retained —
 * that is a redistribution condition, so this script hard-fails when the
 * Copilot CLI packages lack a LICENSE file. If bundling ever becomes a
 * problem, the agreed fallback is a first-run fetch from npm (ADR-0008).
 *
 * ADR-0005: EHT is distributed as closed-source built binaries (macOS
 * signed+notarized, Linux), local-first with no EHT-hosted server.
 *
 * Runnable via `deno task bundle:sdks` or `deno run -A scripts/bundle_sdks.ts`.
 * Idempotent: re-running reinstalls and re-verifies.
 */

import { fromFileUrl, join, resolve } from "@std/path";

/** Provider SDK versions bundled into every distribution binary (ADR-0008). */
const SDKS = {
  "@anthropic-ai/claude-agent-sdk": "^0.3.233",
  "@cursor/sdk": "^1.0.28",
  "@github/copilot-sdk": "^1.0.11",
  "@moonshot-ai/kimi-agent-sdk": "^0.1.8",
  "@mastra/core": "^1.59.0",
  "@mariozechner/pi-coding-agent": "^0.73.1",
  "@oh-my-pi/pi-coding-agent": "^17.3.5",
  "@cline/sdk": "^0.0.75",
} as const;

const ROOT = resolve(fromFileUrl(import.meta.url), "..", "..");
const VENDOR = join(ROOT, "vendor");
const NODE_MODULES = join(VENDOR, "node_modules");

const LICENSE_RE = /^(licen[cs]e|notice|copying|copyright)(\.|_|$)/i;

function fail(message: string): never {
  console.error(`error: ${message}`);
  Deno.exit(1);
}

async function ensureNpm(): Promise<void> {
  try {
    const { code } = await new Deno.Command("npm", {
      args: ["--version"],
      stdout: "null",
      stderr: "null",
    }).output();
    if (code !== 0) throw new Error("non-zero exit");
  } catch {
    fail(
      "npm not found on PATH. Node.js/npm is required at build time to fetch " +
        "the Provider SDKs into vendor/ (ADR-0008). Install Node.js and retry.",
    );
  }
}

async function writeVendorManifest(): Promise<void> {
  await Deno.mkdir(VENDOR, { recursive: true });
  const manifest = {
    name: "eht-vendor",
    private: true,
    description:
      "Provider SDKs bundled into the EHT distribution binaries (ADR-0008).",
    dependencies: { ...SDKS },
  };
  await Deno.writeTextFile(
    join(VENDOR, "package.json"),
    JSON.stringify(manifest, null, 2) + "\n",
  );
}

async function npmInstall(): Promise<void> {
  console.log(
    "Installing Provider SDKs into vendor/ (npm install --omit=dev)…",
  );
  const { code } = await new Deno.Command("npm", {
    args: ["install", "--prefix", VENDOR, "--omit=dev"],
    cwd: ROOT,
    stdout: "inherit",
    stderr: "inherit",
  }).output();
  if (code !== 0) fail(`npm install exited with code ${code}`);
}

type InstalledPackage = {
  name: string;
  version: string;
  licenseFiles: string[];
};

async function readInstalledPackage(dir: string): Promise<InstalledPackage> {
  const manifestPath = join(dir, "package.json");
  const manifest = JSON.parse(await Deno.readTextFile(manifestPath));
  const licenseFiles: string[] = [];
  for await (const entry of Deno.readDir(dir)) {
    if (entry.isFile && LICENSE_RE.test(entry.name)) {
      licenseFiles.push(entry.name);
    }
  }
  licenseFiles.sort();
  return {
    name: manifest.name ?? "(unnamed)",
    version: manifest.version ?? "?",
    licenseFiles,
  };
}

/** Enumerate every top-level installed package, including scoped ones. */
async function collectInstalled(): Promise<InstalledPackage[]> {
  const packages: InstalledPackage[] = [];
  for await (const entry of Deno.readDir(NODE_MODULES)) {
    if (!entry.isDirectory || entry.name.startsWith(".")) continue;
    if (entry.name.startsWith("@")) {
      const scopeDir = join(NODE_MODULES, entry.name);
      for await (const scoped of Deno.readDir(scopeDir)) {
        if (scoped.isDirectory) {
          packages.push(
            await readInstalledPackage(join(scopeDir, scoped.name)),
          );
        }
      }
    } else {
      packages.push(await readInstalledPackage(join(NODE_MODULES, entry.name)));
    }
  }
  packages.sort((a, b) => a.name.localeCompare(b.name));
  return packages;
}

function printTable(packages: InstalledPackage[]): void {
  const rows = packages.map((pkg) => [
    `${pkg.name}@${pkg.version}`,
    pkg.licenseFiles.length > 0 ? pkg.licenseFiles.join(", ") : "(none)",
  ]);
  const width = Math.max(
    ...rows.map(([name]) => name.length),
    "package".length,
  );
  console.log(`\n${"package".padEnd(width)}  license/notice files`);
  console.log(`${"-".repeat(width)}  --------------------`);
  for (const [name, licenses] of rows) {
    console.log(`${name.padEnd(width)}  ${licenses}`);
  }
}

async function main(): Promise<void> {
  await ensureNpm();
  await writeVendorManifest();
  await npmInstall();

  const installed = await collectInstalled();

  for (const sdk of Object.keys(SDKS)) {
    if (!installed.some((pkg) => pkg.name === sdk)) {
      fail(
        `expected Provider SDK "${sdk}" was not installed under vendor/node_modules`,
      );
    }
  }

  printTable(installed);

  // ADR-0008 redistribution condition: the GitHub Copilot CLI — the
  // `@github/copilot` package auto-bundled by @github/copilot-sdk, plus its
  // per-platform `@github/copilot-<os>-<arch>` binaries — must ship unmodified
  // WITH LICENSE.md / copyright notices retained. Hard-fail when absent.
  const copilotCli = installed.filter(
    (pkg) =>
      pkg.name === "@github/copilot" ||
      (pkg.name.startsWith("@github/copilot-") &&
        pkg.name !== "@github/copilot-sdk"),
  );
  const unlicensed = copilotCli.filter(
    (pkg) => !pkg.licenseFiles.some((file) => /^licen[cs]e/i.test(file)),
  );
  if (copilotCli.length === 0 || unlicensed.length > 0) {
    fail(
      `GitHub Copilot CLI package(s) missing LICENSE.md: ${
        unlicensed.map((pkg) => `${pkg.name}@${pkg.version}`).join(", ") ||
        "(none installed)"
      } — redistributing the Copilot CLI without it violates the ADR-0008 ` +
        "redistribution condition. Restore the file (reinstall unmodified) or " +
        "switch to the first-run fetch fallback.",
    );
  }

  const missing = installed.filter((pkg) => pkg.licenseFiles.length === 0);
  if (missing.length > 0) {
    console.warn(
      `\nwarning: no LICENSE/NOTICE file found for: ${
        missing.map((pkg) => `${pkg.name}@${pkg.version}`).join(", ")
      } — review redistribution terms before shipping (ADR-0005).`,
    );
  }

  console.log("\nvendor/ is ready for `deno compile --include vendor`.");
}

await main();

import { fromFileUrl, join, resolve } from "@std/path";

const POLL_INTERVAL_MS = 50;
const TIMEOUT_MS = 10_000;

async function waitFor(
  win: { executeJs(script: string): Promise<unknown> },
  expression: string,
  description: string,
): Promise<void> {
  const deadline = Date.now() + TIMEOUT_MS;
  let lastError: unknown;
  while (Date.now() < deadline) {
    try {
      const result = await win.executeJs(`Boolean(${expression})`);
      if (
        result === true ||
        result === "true" ||
        (typeof result === "object" &&
          result !== null &&
          "ok" in result &&
          result.ok === true &&
          "value" in result &&
          result.value === true)
      ) return;
      lastError = `condition returned ${JSON.stringify(result)}`;
    } catch (error) {
      lastError = error;
    }
    await new Promise((resolve) => setTimeout(resolve, POLL_INTERVAL_MS));
  }
  const detail = lastError ? `: ${String(lastError)}` : "";
  throw new Error(`Timed out waiting for ${description}${detail}`);
}

/** Drives the real Desktop webview through BrowserWindow.executeJs(). */
export async function runDesktopE2e(
  win: { executeJs(script: string): Promise<unknown> },
): Promise<void> {
  const selectedWorkspace = Deno.env.get("EHT_E2E_WORKSPACE");
  if (!selectedWorkspace) {
    throw new Error("EHT_E2E_WORKSPACE is required");
  }
  const workspace = await Deno.makeTempDir({ prefix: "eht-desktop-e2e-" });
  try {
    await waitFor(
      win,
      `document.readyState === "complete" &&
        document.querySelector("#app")?.hidden === false &&
        document.querySelector("#conn")?.dataset.state === "online" &&
        document.styleSheets.length > 0`,
      "the UI and authenticated stream",
    );

    await win.executeJs(`(() => {
      const input = document.querySelector("#workspace-path");
      const form = document.querySelector("#workspace-form");
      if (!(input instanceof HTMLInputElement) || !(form instanceof HTMLFormElement)) {
        throw new Error("workspace form is missing");
      }
      input.value = ${JSON.stringify(workspace)};
      form.requestSubmit();
    })()`);

    await waitFor(
      win,
      `(() => {
        const path = ${JSON.stringify(workspace)};
        const chip = [...document.querySelectorAll("#workspace-chips .chip")]
          .find((element) => element.getAttribute("title") === path);
        return chip?.getAttribute("aria-pressed") === "true" &&
          document.querySelector("#workspace-path")?.value === "" &&
          document.querySelectorAll("#toasts .toast-error").length === 0;
      })()`,
      "the Workspace binding round-trip",
    );

    await win.executeJs(`(() => {
      const input = document.querySelector("#workspace-path");
      const form = document.querySelector("#workspace-form");
      if (!(input instanceof HTMLInputElement) || !(form instanceof HTMLFormElement)) {
        throw new Error("workspace form is missing");
      }
      if (input.value !== "") throw new Error("workspace input is not empty");
      form.requestSubmit();
    })()`);

    await waitFor(
      win,
      `(() => {
        const path = ${JSON.stringify(selectedWorkspace)};
        const chip = [...document.querySelectorAll("#workspace-chips .chip")]
          .find((element) => element.getAttribute("title") === path);
        return chip?.getAttribute("aria-pressed") === "true" &&
          document.querySelectorAll("#toasts .toast-error").length === 0;
      })()`,
      "the native Workspace picker round-trip",
    );
  } finally {
    await Deno.remove(workspace, { recursive: true });
  }
}

async function run(): Promise<void> {
  if (Deno.build.os !== "darwin" && Deno.build.os !== "linux") {
    throw new Error(`Desktop E2E is unsupported on ${Deno.build.os}`);
  }
  const config = JSON.parse(
    await Deno.readTextFile(new URL("../deno.json", import.meta.url)),
  ) as { tasks?: Record<string, string> };
  for (const task of ["dev", "desktop"]) {
    if (!config.tasks?.[task]?.includes("--include src/ui")) {
      throw new Error(
        `${task} task must include src/ui in the desktop artifact`,
      );
    }
  }
  const root = resolve(fromFileUrl(import.meta.url), "..", "..");
  const tempDir = await Deno.makeTempDir({ prefix: "eht-desktop-bundle-" });
  const selectedWorkspace = await Deno.makeTempDir({
    prefix: "eht-desktop-selected-",
  });
  const output = Deno.build.os === "darwin"
    ? join(tempDir, "EHT")
    : join(tempDir, "EHT.AppImage");
  try {
    const build = await new Deno.Command(Deno.execPath(), {
      args: [
        "desktop",
        "-A",
        "--include",
        "src/ui",
        "--output",
        output,
        "main.ts",
      ],
      cwd: root,
      stdout: "inherit",
      stderr: "inherit",
    }).output();
    if (!build.success) {
      throw new Error(`deno desktop exited with code ${build.code}`);
    }
    const executable = Deno.build.os === "darwin"
      ? join(`${output}.app`, "Contents", "MacOS", "laufey_webview")
      : output;
    const result = await new Deno.Command(executable, {
      args: ["--e2e"],
      cwd: root,
      env: { ...Deno.env.toObject(), EHT_E2E_WORKSPACE: selectedWorkspace },
      stdout: "inherit",
      stderr: "inherit",
    }).output();
    if (!result.success) {
      throw new Error(`Desktop app exited with code ${result.code}`);
    }
  } finally {
    await Deno.remove(tempDir, { recursive: true });
    await Deno.remove(selectedWorkspace, { recursive: true });
  }
}

if (import.meta.main) await run();

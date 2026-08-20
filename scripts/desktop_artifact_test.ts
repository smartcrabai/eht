import { assert, assertStringIncludes } from "@std/assert";

/**
 * Build the same kind of artifact used by the desktop task and verify that
 * dynamically loaded UI assets are embedded in it. Source-tree UI tests do
 * not catch a missing --include src/ui flag.
 */
Deno.test("desktop artifact embeds the UI assets", async () => {
  const config = JSON.parse(
    await Deno.readTextFile(new URL("../deno.json", import.meta.url)),
  ) as { tasks?: Record<string, string> };
  for (const task of ["dev", "desktop"]) {
    assertStringIncludes(
      config.tasks?.[task] ?? "",
      "--include src/ui",
      `${task} task must include src/ui in the desktop artifact`,
    );
  }

  const tempDir = await Deno.makeTempDir({ prefix: "eht-desktop-artifact-" });
  const output = `${tempDir}/eht.app`;

  try {
    const result = await new Deno.Command(Deno.execPath(), {
      args: [
        "desktop",
        "-A",
        "--include",
        "src/ui",
        "--output",
        output,
        "main.ts",
      ],
      stdout: "piped",
      stderr: "piped",
    }).output();
    const outputText = new TextDecoder().decode(result.stdout) +
      new TextDecoder().decode(result.stderr);

    assert(
      result.success,
      `desktop artifact build failed:\n${outputText}`,
    );
    assertStringIncludes(
      outputText,
      "ui/*",
      "desktop artifact must embed src/ui",
    );
  } finally {
    await Deno.remove(tempDir, { recursive: true });
  }
});

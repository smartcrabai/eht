import { assertEquals, assertThrows } from "@std/assert";
import { buildShell, isDenoDesktopAvailable, type ShellDeps } from "./main.ts";
import { WorkspaceStore } from "./src/session.ts";
import type { Session, VisibilitySettings } from "./src/types.ts";

function shellDeps(
  list: () => Session[],
): ShellDeps & { visibility: VisibilitySettings } {
  const visibility: VisibilitySettings = {
    toolCall: "rolling",
    userOutput: "rolling",
    thought: "hidden",
    rollingMaxLines: 50,
  };
  return {
    sessions: { list },
    workspaces: new WorkspaceStore(),
    visibility,
    stream: () => ({ port: 1234, token: "t" }),
  };
}

function session(id: string): Session {
  return Object.freeze({
    id,
    provider: "claude",
    workspace: Object.freeze({ path: "/tmp/ws" }),
    status: "running",
    nativeRef: "ref",
    createdAt: "2026-08-17T00:00:00.000Z",
  });
}

Deno.test("buildShell exposes the EHT window title", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.title, "EHT");
});

Deno.test("buildShell listSessions maps sessions to sidebar shape", () => {
  let calls = 0;
  const shell = buildShell(
    shellDeps(() => {
      calls += 1;
      return [session("s1"), session("s2")];
    }),
  );
  assertEquals(shell.bindings.listSessions(), [
    { id: "s1", provider: "claude", status: "running" },
    { id: "s2", provider: "claude", status: "running" },
  ]);
  assertEquals(calls, 1);
});

Deno.test("buildShell openWorkspace echoes the given path", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.bindings.openWorkspace("/tmp/eht"), {
    ok: true,
    path: "/tmp/eht",
  });
});

Deno.test("buildShell openWorkspace rejects non-absolute paths", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.openWorkspace("relative/path"));
  assertThrows(() => shell.bindings.openWorkspace(42));
});

Deno.test("buildShell setVisibility accepts every valid category/mode", () => {
  const shell = buildShell(shellDeps(() => []));
  const categories = ["toolCall", "userOutput", "thought"];
  const modes = ["hidden", "rolling", "full"];
  for (const category of categories) {
    for (const mode of modes) {
      assertEquals(
        shell.bindings.setVisibility(category, mode),
        { ok: true },
        `expected ${category}/${mode} to be accepted`,
      );
    }
  }
});

Deno.test("buildShell setVisibility rejects invalid category", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.setVisibility("banana", "full"));
});

Deno.test("buildShell setVisibility rejects invalid mode", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.setVisibility("thought", "banana"));
});

Deno.test("buildShell setVisibility mutates the shared settings", () => {
  const deps = shellDeps(() => []);
  const shell = buildShell(deps);
  shell.bindings.setVisibility("thought", "full");
  assertEquals(deps.visibility.thought, "full");
  shell.bindings.setVisibility("toolCall", "hidden");
  assertEquals(deps.visibility.toolCall, "hidden");
});

Deno.test("buildShell streamInfo returns the stream coordinates", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.bindings.streamInfo(), { port: 1234, token: "t" });
});

Deno.test("isDenoDesktopAvailable returns a boolean", () => {
  const result = isDenoDesktopAvailable();
  assertEquals(typeof result, "boolean");
});

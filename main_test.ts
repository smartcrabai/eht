import { assertEquals, assertThrows } from "@std/assert";
import { buildShell, isDenoDesktopAvailable, type ShellDeps } from "./main.ts";
import { MAGIC_WORDS } from "./src/domain/magic_words.ts";
import type { Session, VisibilitySettings } from "./src/types.ts";

function fakeApp(sessions: () => Session[]): ShellDeps["app"] {
  return {
    listProviders: () => [{
      id: "claude",
      capabilities: null,
      available: true,
    }],
    listWorkspaces: () => ["/tmp/ws"],
    openWorkspace: (path: string) => {
      if (!path.startsWith("/")) throw new Error("must be absolute");
      return { ok: true as const, path };
    },
    listSessions: sessions,
    createSession: () => Promise.reject(new Error("unused in shell tests")),
    resumeSession: () => Promise.resolve({ ok: true as const }),
    sendPrompt: () => ({ ok: true as const }),
    interrupt: () => Promise.resolve({ ok: true as const }),
    setPlanMode: () =>
      Promise.resolve({ enforced: true, deniedTools: [] as string[] }),
    setModel: () => Promise.resolve({ ok: true as const }),
    answerQuestion: () => ({ ok: true as const }),
  };
}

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
    app: fakeApp(list),
    visibility,
    pickWorkspace: () => null,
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
    {
      id: "s1",
      provider: "claude",
      status: "running",
      nativeRef: "ref",
      createdAt: "2026-08-17T00:00:00.000Z",
      workspace: { path: "/tmp/ws" },
    },
    {
      id: "s2",
      provider: "claude",
      status: "running",
      nativeRef: "ref",
      createdAt: "2026-08-17T00:00:00.000Z",
      workspace: { path: "/tmp/ws" },
    },
  ]);
  assertEquals(calls, 1);
});

Deno.test("buildShell listProviders delegates to the app", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.bindings.listProviders(), [
    { id: "claude", capabilities: null, available: true },
  ]);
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

Deno.test("buildShell createSession rejects unknown providers", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.createSession("banana", "/tmp/ws"));
  assertThrows(() => shell.bindings.createSession("claude", 42));
});

Deno.test("buildShell sendPrompt validates its arguments", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.sendPrompt("", "hello"));
  assertThrows(() => shell.bindings.sendPrompt("s1", 42));
  assertEquals(shell.bindings.sendPrompt("s1", "hello"), { ok: true });
});

Deno.test("buildShell setPlanMode requires a boolean active flag", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.setPlanMode("s1", "yes"));
});

Deno.test("buildShell answerQuestion validates its arguments", () => {
  const shell = buildShell(shellDeps(() => []));
  assertThrows(() => shell.bindings.answerQuestion(1, "a"));
  assertThrows(() => shell.bindings.answerQuestion("req-1", 1));
  assertEquals(shell.bindings.answerQuestion("req-1", ""), { ok: true });
  assertEquals(shell.bindings.answerQuestion("req-2", "answer"), { ok: true });
});

Deno.test("buildShell magicWords returns the hardcoded list", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.bindings.magicWords(), MAGIC_WORDS);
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

Deno.test("buildShell getVisibility returns a copy of the settings", () => {
  const deps = shellDeps(() => []);
  const shell = buildShell(deps);
  const view = shell.bindings.getVisibility() as VisibilitySettings;
  assertEquals(view.thought, "hidden");
  view.thought = "full";
  assertEquals(deps.visibility.thought, "hidden"); // mutation must not leak
});

Deno.test("buildShell streamInfo returns the stream coordinates", () => {
  const shell = buildShell(shellDeps(() => []));
  assertEquals(shell.bindings.streamInfo(), { port: 1234, token: "t" });
});

Deno.test("isDenoDesktopAvailable mirrors the BrowserWindow global", () => {
  // `deno test` runs outside Deno Desktop: no BrowserWindow → false.
  assertEquals(isDenoDesktopAvailable(), false);
  const desktop = Deno as { BrowserWindow?: unknown };
  desktop.BrowserWindow = class {};
  try {
    assertEquals(isDenoDesktopAvailable(), true);
  } finally {
    delete desktop.BrowserWindow;
  }
});

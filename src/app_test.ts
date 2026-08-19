import { assert, assertEquals, assertRejects } from "@std/assert";
import { fromFileUrl } from "@std/path";
import { AdapterHost } from "./adapter_host.ts";
import { EhtApp } from "./app.ts";
import { SessionStore, WorkspaceStore } from "./session.ts";
import type { SessionStatus } from "./types.ts";

const FAKE_ADAPTER = fromFileUrl(
  new URL("./testdata/fake_adapter.ts", import.meta.url),
);

interface Captured {
  event: string;
  payload: unknown;
}

/** EhtApp wired to the fake adapter fixture; broadcasts + hosts captured. */
function makeApp(workspace = "/tmp/eht-app-test") {
  const events: Captured[] = [];
  const hosts: AdapterHost[] = [];
  const sessions = new SessionStore();
  const app = new EhtApp({
    sessions,
    workspaces: new WorkspaceStore(),
    stream: {
      broadcast: (event, payload) => {
        events.push({ event, payload });
      },
    },
    bridge: () => ({ url: "http://127.0.0.1:1/tool", token: "bridge-token" }),
    mcpServerModule: "/nonexistent/mcp_stdio.ts",
    adapterModules: {
      // The fixture poses as "claude" (storeVerified=true in its flags).
      claude: { module: FAKE_ADAPTER },
    },
    hostFactory: (provider, spec) => {
      const host = new AdapterHost({
        provider,
        adapterModule: spec.module,
        runtime: spec.runtime,
      });
      // Fixture echoes the createSession mcp param as a "mcp" notification;
      // register before start so the replay covers the very first turn.
      host.onEvent("mcp", (payload) => events.push({ event: "mcp", payload }));
      hosts.push(host);
      return host;
    },
  });
  return { app, sessions, events, hosts, workspace };
}

function payloads(events: Captured[], event: string): unknown[] {
  return events.filter((e) => e.event === event).map((e) => e.payload);
}

/** Poll until cond() or the deadline; for async broadcast assertions. */
async function until(cond: () => boolean, ms = 3000): Promise<void> {
  const start = Date.now();
  while (!cond()) {
    if (Date.now() - start > ms) throw new Error("until: condition not met");
    const { promise, resolve } = Promise.withResolvers<void>();
    setTimeout(resolve, 10);
    await promise;
  }
}

async function cleanup(app: EhtApp, workspace: string) {
  await app.shutdown();
  await Deno.remove(`${workspace}/.eht`, { recursive: true }).catch(() => {});
}

Deno.test("createSession wires host, stores session, broadcasts + mcp info", async () => {
  const { app, sessions, events, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    assertEquals(session.provider, "claude");
    assertEquals(session.nativeRef, `ref:${workspace}`);
    assertEquals(session.status, "idle");
    assertEquals(session.capabilities.supportsCustomToolApi, true);
    assertEquals(sessions.list().length, 1);

    // Sidebar refresh broadcast.
    const refreshes = payloads(events, "sessions");
    assert(refreshes.length >= 1);
    const last = refreshes.at(-1) as { sessions: unknown[] };
    assertEquals(last.sessions.length, 1);

    // ADR-0007: the MCP executable + args + bridge env reached the adapter.
    const mcp = payloads(events, "mcp").at(-1) as {
      command: string;
      args: string[];
      env: Record<string, string>;
    };
    assertEquals(mcp.command, "deno");
    assertEquals(mcp.args, ["run", "-A", "/nonexistent/mcp_stdio.ts"]);
    assertEquals(mcp.env.EHT_TOOL_BRIDGE_URL, "http://127.0.0.1:1/tool");
    assertEquals(mcp.env.EHT_TOOL_BRIDGE_TOKEN, "bridge-token");

    // listProviders now reports real capabilities for claude.
    const claude = app.listProviders().find((p) => p.id === "claude");
    assertEquals(claude?.available, true);
    assertEquals(claude?.capabilities?.supportsMidSessionModelSwitch, true);
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("prompt round-trip streams output and drives Session Status", async () => {
  const { app, sessions, events, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    app.sendPrompt(session.id, "hello");
    await until(() =>
      sessions.get(session.id)?.status === "idle" &&
      payloads(events, "stream").length >= 2
    );

    const stream = payloads(events, "stream") as {
      sessionRef: string;
      category: string;
      text: string;
    }[];
    assertEquals(stream[0], {
      sessionRef: `ref:${workspace}`,
      category: "userOutput",
      text: "echo:hello",
    });
    assertEquals(stream[1].category, "thought");

    // Status walked running -> idle via the fixture's notifications.
    const seen = new Set<SessionStatus>();
    for (const p of payloads(events, "sessions")) {
      const s = (p as { sessions: { status: SessionStatus }[] }).sessions[0];
      if (s) seen.add(s.status);
    }
    assert(seen.has("running"));
    assert(seen.has("idle"));
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("adapter crash marks the running Session error (ADR-0006)", async () => {
  const { app, sessions, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    app.sendPrompt(session.id, "crash"); // fixture exits 1 mid-turn
    await until(() => sessions.get(session.id)?.status === "error");
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("setPlanMode round-trips and echoes plan.mode to the UI", async () => {
  const { app, events, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    const result = await app.setPlanMode(session.id, true);
    assertEquals(result, { enforced: true, deniedTools: ["Write"] });
    const planMode = payloads(events, "plan.mode").at(-1) as {
      sessionRef: string;
      active: boolean;
      enforced: boolean;
    };
    assertEquals(planMode, {
      sessionRef: `ref:${workspace}`,
      active: true,
      enforced: true,
    });
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("resumeSession passes through natively (ADR-0001/0002)", async () => {
  const { app, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    assertEquals(await app.resumeSession(session.id), { ok: true });
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("eht_question round-trips through the UI answer", async () => {
  const { app, sessions, events, hosts, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    const answerPromise = hosts[0].call("askQuestion", {
      sessionRef: session.nativeRef,
    });
    await until(() => payloads(events, "tool.question").length === 1);
    const question = payloads(events, "tool.question")[0] as {
      requestId: string;
      sessionRef: string;
      question: string;
      options: string[];
    };
    assertEquals(question.question, "pick one");
    assertEquals(question.options, ["a", "b"]);
    assertEquals(question.sessionRef, session.nativeRef);
    // WaitingForInput while the modal is open (CONTEXT.md Session Status).
    await until(() => sessions.get(session.id)?.status === "waitingForInput");
    app.answerQuestion(question.requestId, "b");
    assertEquals(await answerPromise, { answer: "b" });
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("eht_html executes in main and broadcasts Grid Blocks", async () => {
  const { app, events, hosts, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    const blocks = [{
      row: 0,
      col: 0,
      colSpan: 2,
      rowSpan: 1,
      contentType: "text",
      content: "hi",
    }];
    const result = await hosts[0].call("renderHtml", {
      sessionRef: session.nativeRef,
      blocks,
    });
    assertEquals(result, { ok: true, rendered: 1 });
    const html = payloads(events, "tool.html").at(-1) as {
      sessionRef: string;
      blocks: unknown[];
    };
    assertEquals(html.sessionRef, `ref:${workspace}`);
    assertEquals(html.blocks, blocks);
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("executeTool rejects unknown tools", async () => {
  const { app, workspace } = makeApp();
  try {
    await assertRejects(() => app.executeTool({ name: "nope", input: {} }));
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("listProviders mirrors adapter module availability", () => {
  const { app } = makeApp();
  for (const p of app.listProviders()) {
    if (p.id === "claude") {
      assertEquals(p.available, true); // override points at the fixture
    } else {
      // Default src/adapters/<id>.ts — boolean mirrors the filesystem.
      assertEquals(typeof p.available, "boolean");
    }
  }
});

Deno.test("interrupt and setModel round-trip to the adapter host", async () => {
  const { app, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    assertEquals(await app.interrupt(session.id), { ok: true });
    assertEquals(await app.setModel(session.id, "some-model"), { ok: true });
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("concurrent createSession shares one adapter host", async () => {
  const { app, hosts, workspace } = makeApp();
  try {
    // Regression: #ensureHost was check-then-act across awaits — a double
    // fire spawned two children; the loser leaked and its sessions broke.
    const [a, b] = await Promise.all([
      app.createSession("claude", workspace),
      app.createSession("claude", workspace),
    ]);
    assertEquals(hosts.length, 1);
    assert(a.id !== b.id);
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("answerQuestion returns the session from WaitingForInput to running", async () => {
  const { app, sessions, events, hosts, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    const answerPromise = hosts[0].call("askQuestion", {
      sessionRef: session.nativeRef,
    });
    await until(() => sessions.get(session.id)?.status === "waitingForInput");
    const question = payloads(events, "tool.question")[0] as {
      requestId: string;
    };
    app.answerQuestion(question.requestId, "a");
    assertEquals(sessions.get(session.id)?.status, "running");
    await answerPromise;
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("host crash rejects a pending question and forgets its requestId", async () => {
  const { app, sessions, events, hosts, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    void hosts[0].call("askQuestion", { sessionRef: session.nativeRef })
      .catch(() => {}); // the askQuestion call itself dies with the host
    await until(() => payloads(events, "tool.question").length === 1);
    const question = payloads(events, "tool.question")[0] as {
      requestId: string;
    };
    await until(() => sessions.get(session.id)?.status === "waitingForInput");
    app.sendPrompt(session.id, "crash"); // fixture exits 1 mid-turn
    await until(() => sessions.get(session.id)?.status === "error");
    // The pending question was rejected + removed, not left hanging.
    try {
      app.answerQuestion(question.requestId, "a");
      throw new Error("answerQuestion should have thrown");
    } catch (err) {
      assert(String(err).includes("Unknown question"));
    }
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("executeTool attributes unattributed bridge calls to the sole active session", async () => {
  const { app, sessions, events, hosts, workspace } = makeApp();
  try {
    // ADR-0007: the shared MCP server cannot send sessionRef; the fallback
    // attributes the call when exactly one session is mid-turn.
    const session = await app.createSession("claude", workspace);
    const answerPromise = hosts[0].call("askQuestion", {
      sessionRef: session.nativeRef,
    });
    await until(() => sessions.get(session.id)?.status === "waitingForInput");
    const blocks = [{
      row: 0,
      col: 0,
      colSpan: 1,
      rowSpan: 1,
      contentType: "text",
      content: "hi",
    }];
    // No sessionRef — the MCP bridge path.
    await app.executeTool({ name: "eht_html", input: { blocks } });
    const html = payloads(events, "tool.html").at(-1) as {
      sessionRef: string;
    };
    assertEquals(html.sessionRef, session.nativeRef);
    const question = payloads(events, "tool.question")[0] as {
      requestId: string;
    };
    app.answerQuestion(question.requestId, "a");
    await answerPromise;
  } finally {
    await cleanup(app, workspace);
  }
});

Deno.test("streamReconnected re-broadcasts pending questions after a reload", async () => {
  const { app, sessions, events, hosts, workspace } = makeApp();
  try {
    const session = await app.createSession("claude", workspace);
    const answerPromise = hosts[0].call("askQuestion", {
      sessionRef: session.nativeRef,
    });
    await until(() => sessions.get(session.id)?.status === "waitingForInput");
    const before = payloads(events, "tool.question").length;
    app.streamReconnected();
    const questions = payloads(events, "tool.question");
    assertEquals(questions.length, before + 1);
    const rebroadcast = questions.at(-1) as {
      sessionRef: string;
      question: string;
    };
    assertEquals(rebroadcast.sessionRef, session.nativeRef);
    assertEquals(rebroadcast.question, "pick one");
    const question = questions[0] as { requestId: string };
    app.answerQuestion(question.requestId, "a");
    await answerPromise;
  } finally {
    await cleanup(app, workspace);
  }
});

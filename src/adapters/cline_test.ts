import { assert, assertEquals, assertRejects } from "@std/assert";
import type * as ClineSdk from "@cline/sdk";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import { CAPABILITIES, ClineDriver, type ClineSdkModule } from "./cline.ts";

function makeEhtTools(): ToolSpec[] {
  return ["eht_html", "eht_question", "eht_plan"].map((name) => ({
    name,
    description: `fake ${name}`,
    inputSchema: { type: "object" },
    execute: async () => ({ ok: true }),
  }));
}

const MCP = {
  command: "deno",
  args: ["run", "-A", "src/tools/mcp_stdio.ts"],
  env: {
    EHT_TOOL_BRIDGE_URL: "http://127.0.0.1:8123/tool",
    EHT_TOOL_BRIDGE_TOKEN: "tok",
  },
};

function makeCtx() {
  const streams: StreamEvent[] = [];
  const statuses: Array<{ ref: string; status: SessionStatus }> = [];
  const toolsForRefs: string[] = [];
  const ctx: HostContext = {
    ehtTools: makeEhtTools(),
    toolsFor: (ref) => {
      toolsForRefs.push(ref);
      return makeEhtTools();
    },
    toolsForLateBound: (_getRef: () => string) => makeEhtTools(),
    emitStream: (event) => streams.push(event),
    emitStatus: (ref, status) => statuses.push({ ref, status }),
    env: {},
  };
  return { ctx, streams, statuses, toolsForRefs };
}

function fakeSdk(events: unknown[] = []) {
  const calls = {
    coreOptions: undefined as Record<string, unknown> | undefined,
    starts: [] as Array<Record<string, unknown>>,
    sends: [] as Array<Record<string, unknown>>,
    aborts: [] as string[],
    updates: [] as unknown[],
    coreCreates: 0,
  };
  const listeners: Array<(event: unknown) => void> = [];
  let settings: ClineSdk.McpSettingsFile = { mcpServers: {} };
  let sendError: Error | undefined;
  const core = {
    async start(input: unknown) {
      calls.starts.push(input as Record<string, unknown>);
      return { sessionId: "cline-session" };
    },
    async send(input: unknown) {
      calls.sends.push(input as Record<string, unknown>);
      if (sendError) throw sendError;
      for (const event of events) {
        for (const listener of listeners) listener(event);
      }
    },
    async abort(sessionId: string) {
      calls.aborts.push(sessionId);
    },
    async dispose() {},
    subscribe(listener: (event: unknown) => void) {
      listeners.push(listener);
      return () => {};
    },
  } as unknown as ClineSdk.ClineCore;
  const ClineCore = {
    create: async (options: unknown) => {
      calls.coreCreates++;
      calls.coreOptions = options as Record<string, unknown>;
      return core;
    },
  } as unknown as typeof ClineSdk.ClineCore;
  const sdk: ClineSdkModule = {
    ClineCore,
    ALL_DEFAULT_TOOL_NAMES: [
      "read_file",
      "write_to_file",
      "replace_in_file",
      "execute_command",
    ],
    resolveDefaultMcpSettingsPath: () => "/tmp/cline-mcp-settings.json",
    loadMcpSettingsFile: (() => settings) as NonNullable<
      ClineSdkModule["loadMcpSettingsFile"]
    >,
    updateMcpSettingsFile: (async (filePath, mutator) => {
      assertEquals(filePath, "/tmp/cline-mcp-settings.json");
      settings = mutator(
        settings as unknown as Record<string, unknown>,
      ) as unknown as ClineSdk.McpSettingsFile;
      calls.updates.push(settings);
      return settings;
    }) as NonNullable<ClineSdkModule["updateMcpSettingsFile"]>,
  };
  return {
    sdk,
    calls,
    settings: () => settings,
    setSendError: (error: Error) => sendError = error,
  };
}

const session: Session = {
  id: "s1",
  provider: "cline",
  workspace: { path: "/tmp/ws" },
  status: "idle",
  nativeRef: "cline-whatever",
  createdAt: new Date(0).toISOString(),
};

Deno.test("cline capabilities match the contract table", () => {
  assertEquals(CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: false,
    supportsPerToolDisable: false,
    supportsCustomToolApi: false,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: false,
  });
});

Deno.test("createSession installs shared MCP settings and starts ClineCore", async () => {
  const { ctx, toolsForRefs } = makeCtx();
  const { sdk, calls, settings } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    model: "anthropic/claude-test",
    mcp: MCP,
  });
  assertEquals(nativeRef, "cline-session");
  assert(toolsForRefs.includes(nativeRef));
  assertEquals(calls.starts.length, 1);
  const start = calls.starts[0];
  assertEquals((start.config as Record<string, unknown>).cwd, "/tmp/ws");
  assertEquals(
    (start.config as Record<string, unknown>).providerId,
    "anthropic",
  );
  assertEquals(
    (start.config as Record<string, unknown>).modelId,
    "claude-test",
  );
  assertEquals(settings().mcpServers, {
    eht: { transport: { type: "stdio", ...MCP } },
  });
  assertEquals(calls.updates.length, 1);
  await driver.dispose();
  assertEquals(settings().mcpServers, {});
  assertEquals(calls.updates.length, 2);
});

Deno.test("concurrent createSession calls do not resurrect a stale eht entry", async () => {
  const { ctx } = makeCtx();
  const { sdk, calls, settings } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);

  // Two concurrent installs race on the shared settings file; the latch
  // must make the second see the first's entry (early return) instead of
  // recording it as previousMcp.
  await Promise.all([
    driver.createSession({ workspacePath: "/tmp/ws", mcp: MCP }),
    driver.createSession({ workspacePath: "/tmp/ws", mcp: MCP }),
  ]);
  assertEquals(calls.coreCreates, 1);
  assertEquals(settings().mcpServers, {
    eht: { transport: { type: "stdio", ...MCP } },
  });

  // Restore-on-dispose removes the entry: nothing stale is resurrected.
  await driver.dispose();
  assertEquals(settings().mcpServers, {});
});

Deno.test("Cline does not start without the shared MCP configuration", async () => {
  const { ctx } = makeCtx();
  const { sdk } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);
  await assertRejects(
    () => driver.createSession({ workspacePath: "/tmp/ws" }),
    Error,
    "requires opts.mcp",
  );
});

Deno.test("prompt forwards ClineCore events and emits status transitions", async () => {
  const { ctx, streams, statuses } = makeCtx();
  const events = [
    {
      type: "agent_event",
      payload: {
        sessionId: "cline-session",
        event: {
          type: "content_start",
          contentType: "reasoning",
          reasoning: "hmm",
        },
      },
    },
    {
      type: "agent_event",
      payload: {
        sessionId: "cline-session",
        event: {
          type: "content_start",
          contentType: "tool",
          toolName: "eht_question",
          input: "{}",
        },
      },
    },
    {
      type: "pending_prompts",
      payload: { sessionId: "cline-session", prompts: [] },
    },
    {
      type: "chunk",
      payload: { sessionId: "cline-session", stream: "agent", chunk: "answer" },
    },
  ];
  const { sdk } = fakeSdk(events);
  const driver = new ClineDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    mcp: MCP,
  });
  await driver.prompt(nativeRef, "hello");
  assertEquals(
    streams.map((stream) => [stream.sessionRef, stream.category, stream.text]),
    [
      [nativeRef, "thought", "hmm"],
      [nativeRef, "toolCall", "eht_question {}"],
      [nativeRef, "userOutput", "answer"],
    ],
  );
  assertEquals(statuses.map((status) => status.status), [
    "running",
    "waitingForInput",
    "running",
    "idle",
  ]);
});

Deno.test("prompt emits error status and rejects when ClineCore fails", async () => {
  const { ctx, statuses } = makeCtx();
  const { sdk, setSendError } = fakeSdk();
  setSendError(new Error("boom"));
  const driver = new ClineDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    mcp: MCP,
  });
  await assertRejects(() => driver.prompt(nativeRef, "hi"), Error, "boom");
  assertEquals(statuses.map((status) => status.status), ["running", "error"]);
});

Deno.test("setPlanMode denies write-class tools through ClineCore approval callback", async () => {
  const { ctx } = makeCtx();
  const { sdk, calls } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    mcp: MCP,
  });
  const on = await driver.setPlanMode(nativeRef, true);
  assertEquals(on, {
    enforced: true,
    deniedTools: ["write_to_file", "replace_in_file", "execute_command"],
  });
  const capabilities = calls.coreOptions?.capabilities as {
    requestToolApproval: (request: unknown) => { approved: boolean };
  };
  assertEquals(
    capabilities.requestToolApproval({
      sessionId: nativeRef,
      toolName: "write_to_file",
    }),
    { approved: false },
  );
  assertEquals(
    capabilities.requestToolApproval({
      sessionId: nativeRef,
      toolName: "read_file",
    }),
    { approved: true },
  );
  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off, { enforced: false, deniedTools: [] });
  assertEquals(
    capabilities.requestToolApproval({
      sessionId: nativeRef,
      toolName: "write_to_file",
    }),
    { approved: true },
  );
});

Deno.test("interrupt delegates to ClineCore.abort", async () => {
  const { ctx } = makeCtx();
  const { sdk, calls } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    mcp: MCP,
  });
  await driver.interrupt(nativeRef);
  assertEquals(calls.aborts, [nativeRef]);
});

Deno.test("resume throws: native store unverified (ADR-0001)", async () => {
  const { ctx } = makeCtx();
  const { sdk } = fakeSdk();
  const driver = new ClineDriver(ctx, sdk);
  await assertRejects(
    () => driver.resume(session),
    Error,
    "native session store location/shape is unverified",
  );
});

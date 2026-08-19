import { assert, assertEquals, assertRejects } from "@std/assert";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import {
  CAPABILITIES,
  OmpDriver,
  type OmpSdkModule,
  type OmpSessionHandle,
} from "./omp.ts";

function makeEhtTools(): ToolSpec[] {
  return ["eht_html", "eht_question", "eht_plan"].map((name) => ({
    name,
    description: `fake ${name}`,
    inputSchema: { type: "object" },
    execute: async () => ({ ok: true }),
  }));
}

function makeCtx() {
  const streams: StreamEvent[] = [];
  const statuses: Array<{ ref: string; status: SessionStatus }> = [];
  const toolsForRefs: Array<() => string> = [];
  const ctx: HostContext = {
    ehtTools: makeEhtTools(),
    toolsFor: () => makeEhtTools(),
    toolsForLateBound: (getRef) => {
      toolsForRefs.push(getRef);
      return makeEhtTools();
    },
    emitStream: (event) => streams.push(event),
    emitStatus: (ref, status) => statuses.push({ ref, status }),
    env: {},
  };
  return { ctx, streams, statuses, toolsForRefs };
}

/** Fake SDK using the published createAgentSession + AgentSession API. */
function fakeSdk(events: unknown[]) {
  const calls = {
    createAgentSession: [] as Array<Record<string, unknown>>,
    setActiveToolsByName: [] as string[][],
    setModel: [] as unknown[],
    interrupted: 0,
  };
  const listeners: Array<(event: unknown) => void> = [];
  const session = {
    sessionFile: "omp-session.jsonl",
    sessionId: "omp-session-id",
    getActiveToolNames() {
      return ["shell", "view"];
    },
    subscribe(listener: (event: unknown) => void) {
      listeners.push(listener);
      return () => {};
    },
    async prompt(_text: string) {
      for (const event of events) {
        for (const listener of listeners) listener(event);
      }
    },
    async setActiveToolsByName(names: string[]) {
      calls.setActiveToolsByName.push(names);
    },
    getAvailableModels() {
      return [{ id: "m-1" }, { id: "m-2" }];
    },
    async setModel(model: unknown) {
      calls.setModel.push(model);
    },
    async abort() {
      calls.interrupted++;
    },
    async dispose() {},
  } as unknown as OmpSessionHandle;
  const sdk: OmpSdkModule = {
    createAgentSession: (async (opts: unknown) => {
      calls.createAgentSession.push(opts as Record<string, unknown>);
      return { session };
    }) as NonNullable<OmpSdkModule["createAgentSession"]>,
  };
  return { sdk, calls };
}

function toolName(tool: unknown): string {
  const value = tool as { name?: string; id?: string };
  return value.name ?? value.id ?? "";
}

const session: Session = {
  id: "s1",
  provider: "omp",
  workspace: { path: "/tmp/ws" },
  status: "idle",
  nativeRef: "omp-whatever",
  createdAt: new Date(0).toISOString(),
};

Deno.test("omp capabilities match the contract table", () => {
  assertEquals(CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: false,
  });
});

Deno.test("createSession uses the native custom-tool API and late session binding", async () => {
  const { ctx, toolsForRefs } = makeCtx();
  const { sdk, calls } = fakeSdk([]);
  const driver = new OmpDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
    model: "m-1",
    mcp: {
      command: "deno",
      args: ["run", "mcp_stdio.ts"],
      env: {},
    },
  });
  assertEquals(calls.createAgentSession.length, 1);
  assert(toolsForRefs.some((getRef) => getRef() === nativeRef));
  assertEquals(calls.createAgentSession[0].modelPattern, "m-1");
  const customTools = calls.createAgentSession[0].customTools as unknown[];
  assertEquals(customTools.length, 3);
  assertEquals(customTools.map(toolName), [
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
});

Deno.test("prompt forwards SDK events by category and emits status transitions", async () => {
  const { ctx, streams, statuses } = makeCtx();
  const { sdk } = fakeSdk([
    { type: "content_start", contentType: "reasoning", reasoning: "hmm" },
    { type: "tool_execution_start", toolName: "shell", args: "ls" },
    { type: "tool_execution_start", toolName: "eht_question", args: "{}" },
    { type: "tool_execution_end", toolName: "eht_question" },
    { type: "content_start", contentType: "text", text: "answer" },
    { type: "unknown" },
  ]);
  const driver = new OmpDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
  });
  await driver.prompt(nativeRef, "hello");
  assertEquals(
    streams.map((s) => [s.sessionRef, s.category, s.text]),
    [
      [nativeRef, "thought", "hmm"],
      [nativeRef, "toolCall", "shell ls"],
      [nativeRef, "toolCall", "eht_question {}"],
      [nativeRef, "userOutput", "answer"],
    ],
  );
  assertEquals(statuses.map((s) => s.status), [
    "running",
    "waitingForInput",
    "running",
    "idle",
  ]);
});

Deno.test("prompt emits error status and rejects when the turn fails", async () => {
  const { ctx, statuses } = makeCtx();
  const { sdk } = fakeSdk([]);
  const driver = new OmpDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
  });
  const sessionHandle = (driver as unknown as {
    sessions: Map<string, { session: OmpSessionHandle }>;
  })
    .sessions.get(nativeRef)?.session as unknown as { prompt: () => never };
  sessionHandle.prompt = () => {
    throw new Error("boom");
  };
  await assertRejects(() => driver.prompt(nativeRef, "hi"), Error, "boom");
  assertEquals(statuses.map((s) => s.status), ["running", "error"]);
});

Deno.test("setPlanMode removes write-class tools via the native allowlist", async () => {
  const { ctx } = makeCtx();
  const { sdk, calls } = fakeSdk([]);
  const driver = new OmpDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
  });

  const on = await driver.setPlanMode(nativeRef, true);
  assertEquals(on, { enforced: true, deniedTools: [] });
  assertEquals(calls.setActiveToolsByName[0], [
    "eht_html",
    "eht_question",
    "view",
    "eht_plan",
  ]);

  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off, { enforced: false, deniedTools: [] });
  assertEquals(calls.setActiveToolsByName[1], [
    "shell",
    "view",
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
});

Deno.test("setModel and interrupt delegate to the native session", async () => {
  const { ctx } = makeCtx();
  const { sdk, calls } = fakeSdk([]);
  const driver = new OmpDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({
    workspacePath: "/tmp/ws",
  });
  await driver.setModel(nativeRef, "m-2");
  assertEquals(calls.setModel.length, 1);
  await driver.interrupt(nativeRef);
  assertEquals(calls.interrupted, 1);
});

Deno.test("resume throws: native store unverified (ADR-0001)", async () => {
  const { ctx } = makeCtx();
  const { sdk } = fakeSdk([]);
  const driver = new OmpDriver(ctx, sdk);
  await assertRejects(
    () => driver.resume(session),
    Error,
    "native session store location/shape is unverified",
  );
});

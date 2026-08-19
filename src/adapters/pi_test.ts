// ADR-0006/0007/0004/0001: PiDriver behavior with a fake SDK (no npm
// import). The fake mirrors the REAL @mariozechner/pi-coding-agent surface
// the driver uses — createAgentSession({cwd, customTools}) → {session},
// session.prompt() settling per turn, subscribe() event stream,
// setActiveToolsByName() for Plan Mode. Pi has
// nativeSessionStoreVerified=false (ADR-0001), so resume must throw
// descriptively.
import {
  assert,
  assertEquals,
  assertRejects,
  assertStringIncludes,
} from "@std/assert";
import { PI_CAPABILITIES, PiDriver } from "./pi.ts";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as PiSdk from "@mariozechner/pi-coding-agent";

function ehtTool(name: string): ToolSpec {
  return {
    name,
    description: `${name} tool`,
    inputSchema: { type: "object" },
    execute: () => Promise.resolve({ ok: true }),
  };
}

function fakeCtx(
  tools = ["eht_html", "eht_question", "eht_plan"].map(ehtTool),
) {
  const streams: StreamEvent[] = [];
  const statuses: Array<{ ref: string; status: SessionStatus }> = [];
  const ctx: HostContext = {
    ehtTools: tools,
    toolsFor: (_ref: string) => tools,
    toolsForLateBound: (_getRef: () => string) => tools,
    emitStream: (e) => streams.push(e),
    emitStatus: (ref, status) => statuses.push({ ref, status }),
    env: {},
  };
  return { ctx, streams, statuses, tools };
}

/** Real AgentSessionEvent shapes the driver classifies. */
const TURN_EVENTS = [
  {
    type: "message_update",
    message: {},
    assistantMessageEvent: { type: "text_delta", delta: "Pi says hi" },
  },
  {
    type: "message_update",
    message: {},
    assistantMessageEvent: { type: "thinking_delta", delta: "reasoning step" },
  },
  {
    type: "tool_execution_start",
    toolCallId: "t1",
    toolName: "read",
    args: { path: "x" },
  },
];

interface FakeModel {
  id: string;
  provider: string;
}

interface FakeSession {
  sessionId: string;
  sessionFile: string | undefined;
  isStreaming: boolean;
  prompts: string[];
  aborts: number;
  activeToolNames: string[][];
  model: FakeModel | undefined;
  disposals: number;
  subscribe(listener: (event: unknown) => void): () => void;
  prompt(text: string): Promise<void>;
  abort(): Promise<void>;
  setActiveToolsByName(names: string[]): void;
  setModel(model: FakeModel): Promise<void>;
  dispose(): void;
  modelRegistry: {
    find(provider: string, modelId: string): FakeModel | undefined;
    getAvailable(): FakeModel[];
  };
}

function fakeSdk() {
  const createOptions: Array<Record<string, unknown>> = [];
  const sessionsCreated: FakeSession[] = [];
  const registryModels: FakeModel[] = [
    { id: "claude-opus-4-5", provider: "anthropic" },
  ];

  function makeSession(): FakeSession {
    let listener: ((event: unknown) => void) | undefined;
    const session: FakeSession = {
      sessionId: "pi-session-1",
      sessionFile: "/ws/.pi/sessions/pi-session-1.jsonl",
      isStreaming: false,
      prompts: [],
      aborts: 0,
      activeToolNames: [],
      model: undefined,
      disposals: 0,
      subscribe(l) {
        listener = l;
        return () => {};
      },
      prompt(text: string) {
        session.prompts.push(text);
        session.isStreaming = true;
        for (const event of TURN_EVENTS) listener?.(event);
        session.isStreaming = false;
        return Promise.resolve();
      },
      abort() {
        session.aborts++;
        session.isStreaming = false;
        return Promise.resolve();
      },
      setActiveToolsByName(names: string[]) {
        session.activeToolNames.push(names);
      },
      setModel(model: FakeModel) {
        session.model = model;
        return Promise.resolve();
      },
      dispose() {
        session.disposals++;
      },
      modelRegistry: {
        find: (provider: string, modelId: string) =>
          registryModels.find((m) =>
            m.provider === provider && m.id === modelId
          ),
        getAvailable: () => registryModels,
      },
    };
    return session;
  }

  const sdk = {
    createAgentSession(options: Record<string, unknown>) {
      createOptions.push(options);
      const session = makeSession();
      sessionsCreated.push(session);
      return Promise.resolve({ session });
    },
  };
  return { sdk, createOptions, sessionsCreated, registryModels };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  // Minimal structural fake of the real SDK module surface; cast once here.
  const sdk = fakes.sdk as unknown as typeof PiSdk;
  const driver = new PiDriver(ctx, sdk);
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("pi capabilities match the contract table", () => {
  assertEquals(PI_CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: false,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native ref", async () => {
  const { driver, createOptions } = makeDriver();

  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // ADR-0001: the native ref is the Provider's jsonl session file.
  assertEquals(nativeRef, "/ws/.pi/sessions/pi-session-1.jsonl");
  assertEquals(createOptions.length, 1);
  assertEquals(createOptions[0].cwd, "/ws");
  const customTools = createOptions[0].customTools as { name: string }[];
  assertEquals(customTools.map((t) => t.name), [
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses, sessionsCreated } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.prompt(nativeRef, "hello");

  assertEquals(sessionsCreated[0].prompts, ["hello"]);
  assertEquals(
    statuses.map((s) => s.status),
    ["running", "idle"],
  );
  assertEquals(streams.map((s) => s.category), [
    "userOutput",
    "thought",
    "toolCall",
  ]);
  assertEquals(streams[0].text, "Pi says hi");
  assertEquals(streams[1].text, "reasoning step");
  assertStringIncludes(streams[2].text, "read");
});

Deno.test("setPlanMode recomputes the allowlist via applyPlanMode (ADR-0004)", async () => {
  const { driver, sessionsCreated } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });
  const session = sessionsCreated[0];

  const active = await driver.setPlanMode(nativeRef, true);
  assertEquals(active.enforced, true);
  // Write-class tools removed; read-only natives + eht_plan stay.
  const allowlist = session.activeToolNames.at(-1)!;
  assert(allowlist.includes("eht_plan"));
  assert(allowlist.includes("read"));
  assert(!allowlist.includes("write"));
  assert(!allowlist.includes("bash"));

  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off.enforced, false);
  const restored = session.activeToolNames.at(-1)!;
  assert(restored.includes("write"));
});

Deno.test("resume throws descriptively because the native store is unverified (ADR-0001)", async () => {
  const { driver } = makeDriver();
  const session: Session = Object.freeze({
    id: "s1",
    provider: "pi",
    workspace: Object.freeze({ path: "/ws" }),
    status: "idle",
    nativeRef: "native-ref-42",
    createdAt: "2026-08-18T00:00:00.000Z",
  });

  const err = await assertRejects(() => driver.resume(session), Error);
  assertStringIncludes(err.message, "unverified");
  assertStringIncludes(err.message, "ADR-0001");
});

Deno.test("interrupt aborts only while streaming; setModel resolves via registry", async () => {
  const { driver, sessionsCreated } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });
  const session = sessionsCreated[0];

  // Not streaming → descriptive error.
  const err = await assertRejects(() => driver.interrupt(nativeRef), Error);
  assertStringIncludes(err.message, "no active turn");

  session.isStreaming = true;
  await driver.interrupt(nativeRef);
  assertEquals(session.aborts, 1);

  await driver.setModel(nativeRef, "anthropic/claude-opus-4-5");
  assertEquals(session.model?.id, "claude-opus-4-5");

  const missing = await assertRejects(
    () => driver.setModel(nativeRef, "nope/nope"),
    Error,
  );
  assertStringIncludes(missing.message, "not found in the registry");
});

Deno.test("descriptive drift error when the SDK lacks createAgentSession", async () => {
  const { ctx } = fakeCtx();
  const driver = new PiDriver(ctx, {} as unknown as typeof PiSdk);
  const err = await assertRejects(
    () => driver.createSession({ workspacePath: "/ws" }),
    Error,
  );
  assertStringIncludes(err.message, "SDK drift");
});

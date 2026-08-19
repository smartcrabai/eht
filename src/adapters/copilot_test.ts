// ADR-0006/0007/0004: CopilotDriver behavior with a fake SDK (no npm import).
// The fake is a minimal structural stand-in for the real @github/copilot-sdk
// surface the driver calls (CopilotClient.start/stop/createSession/
// resumeSession + CopilotSession.on/sendAndWait/abort/setModel/disconnect),
// cast once at the driver boundary; it records registrations and control
// calls so the tests can assert the adapter contract.
import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { COPILOT_CAPABILITIES, CopilotDriver } from "./copilot.ts";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as CopilotSdk from "@github/copilot-sdk";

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

/** Session options the driver passes to createSession/resumeSession. */
interface FakeSessionOptions {
  workingDirectory?: string;
  streaming?: boolean;
  model?: string;
  tools?: Array<{ name: string }>;
  availableTools?: string[];
}

interface FakeEvent {
  type: string;
  data: Record<string, unknown>;
}

const TURN_EVENTS: FakeEvent[] = [
  { type: "assistant.message_delta", data: { deltaContent: "Hi there" } },
  { type: "assistant.reasoning", data: { content: "thinking aloud" } },
  {
    type: "tool.execution_start",
    data: { toolCallId: "tc1", toolName: "bash" },
  },
];

function fakeSdk() {
  const createdSessions: FakeSessionOptions[] = [];
  const resumed: Array<{ ref: string; options: FakeSessionOptions }> = [];
  const controls = {
    start: 0,
    stop: 0,
    abort: 0,
    disconnect: 0,
    setModel: [] as string[],
  };

  function makeSession(id: string) {
    let handler: ((event: FakeEvent) => void) | undefined;
    return {
      sessionId: id,
      prompts: [] as string[],
      on(h: (event: FakeEvent) => void) {
        handler = h;
        return () => {};
      },
      sendAndWait(input: { prompt: string }) {
        this.prompts.push(input.prompt);
        for (const event of TURN_EVENTS) handler?.(event);
        return Promise.resolve(undefined);
      },
      abort: () => {
        controls.abort++;
        return Promise.resolve();
      },
      setModel: (model: string) => {
        controls.setModel.push(model);
        return Promise.resolve();
      },
      disconnect: () => {
        controls.disconnect++;
        return Promise.resolve();
      },
    };
  }

  class FakeCopilotClient {
    start() {
      controls.start++;
      return Promise.resolve();
    }
    stop() {
      controls.stop++;
      return Promise.resolve([]);
    }
    createSession(options: FakeSessionOptions) {
      createdSessions.push(options);
      return Promise.resolve(makeSession("copilot-native-1"));
    }
    resumeSession(ref: string, options: FakeSessionOptions) {
      resumed.push({ ref, options });
      return Promise.resolve(makeSession(ref));
    }
  }

  const sdk = {
    CopilotClient: FakeCopilotClient,
    defineTool: (name: string, config: { description?: string }) => ({
      name,
      ...config,
    }),
  };

  return { sdk, createdSessions, resumed, controls };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  const driver = new CopilotDriver(
    ctx,
    // Minimal structural fake of the real SDK surface, cast once (contract).
    fakes.sdk as unknown as typeof CopilotSdk,
  );
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("copilot capabilities match the contract table", () => {
  assertEquals(COPILOT_CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: true,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native ref", async () => {
  const { driver, createdSessions } = makeDriver();

  const { nativeRef } = await driver.createSession({
    workspacePath: "/ws",
    model: "gpt-5",
  });

  assertEquals(nativeRef, "copilot-native-1");
  assertEquals(createdSessions.length, 1);
  const options = createdSessions[0];
  assertEquals(options.workingDirectory, "/ws");
  assertEquals(options.model, "gpt-5");
  // ctx.ehtTools registered via the SDK custom-tool API (ADR-0007).
  assertEquals(
    options.tools!.map((t) => t.name),
    ["eht_html", "eht_question", "eht_plan"],
  );
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.prompt(nativeRef, "hi");

  assertEquals(streams, [
    { sessionRef: nativeRef, category: "userOutput", text: "Hi there" },
    { sessionRef: nativeRef, category: "thought", text: "thinking aloud" },
    { sessionRef: nativeRef, category: "toolCall", text: "bash" },
  ]);
  assertEquals(statuses, [
    { ref: nativeRef, status: "running" },
    { ref: nativeRef, status: "idle" },
  ]);
});

Deno.test("setPlanMode re-resumes the session with the applyPlanMode allowlist (ADR-0004)", async () => {
  const { driver, resumed } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  const on = await driver.setPlanMode(nativeRef, true);

  assertEquals(on.enforced, true);
  assertEquals(on.deniedTools, []);
  // The allowlist is re-registered natively by re-resuming the session with
  // availableTools (the SDK has no live allowlist setter).
  const allowlist = resumed.at(-1)!.options.availableTools!;
  assertEquals(resumed.at(-1)!.ref, nativeRef);
  assert(!allowlist.includes("bash"), "write-class tools removed");
  assert(!allowlist.includes("edit"), "write-class tools removed");
  assert(allowlist.includes("view"), "read-class tools kept");
  assert(allowlist.includes("eht_plan"), "EHT plan tool injected");

  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off.enforced, false);
  assertEquals(resumed.at(-1)!.options.availableTools, undefined);
});

Deno.test("resume passes nativeRef verbatim to the Provider-native resume (ADR-0001)", async () => {
  const { driver, resumed } = makeDriver();
  const session: Session = {
    id: "s1",
    provider: "copilot",
    workspace: { path: "/ws" },
    status: "idle",
    nativeRef: "copilot-store-ref-42",
    createdAt: new Date(0).toISOString(),
  };

  await driver.resume(session);

  assertEquals(resumed.length, 1);
  assertEquals(resumed[0].ref, "copilot-store-ref-42");
  // EHT tools re-registered on the resumed session too.
  assertEquals(
    resumed[0].options.tools!.map((t) => t.name),
    ["eht_html", "eht_question", "eht_plan"],
  );
});

Deno.test("interrupt and setModel reach the SDK session control methods", async () => {
  const { driver, controls } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.interrupt(nativeRef);
  await driver.setModel(nativeRef, "claude-sonnet");

  assertEquals(controls.abort, 1);
  assertEquals(controls.setModel, ["claude-sonnet"]);
});

Deno.test("descriptive drift error when the SDK lacks a client export", async () => {
  const { ctx } = fakeCtx();
  const driver = new CopilotDriver(ctx, {} as unknown as typeof CopilotSdk);

  let caught: unknown;
  try {
    await driver.createSession({ workspacePath: "/ws" });
  } catch (err) {
    caught = err;
  }
  assert(caught instanceof Error);
  assertStringIncludes(caught.message, "SDK drift");
  assertStringIncludes(caught.message, "CopilotClient");
});

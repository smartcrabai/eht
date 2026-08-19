// ADR-0006/0007/0001: CursorDriver behavior with a fake SDK (no npm import).
// The fake mirrors the REAL @cursor/sdk surface the driver uses — static
// Agent.create({local:{cwd, customTools}}) → SDKAgent, agent.send() → Run
// with stream()/wait()/cancel(). Cursor has nativeSessionStoreVerified=false
// (ADR-0001), so resume must throw descriptively; Plan Mode and mid-session
// model switch are not offered (Capability Flags, contract table).
import { assertEquals, assertRejects, assertStringIncludes } from "@std/assert";
import { CURSOR_CAPABILITIES, CursorDriver } from "./cursor.ts";
import type { AdapterDriver, HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as CursorSdk from "@cursor/sdk";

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

/** Real SDKMessage shapes the driver classifies. */
const TURN_MESSAGES = [
  {
    type: "assistant",
    agent_id: "cursor-agent-1",
    run_id: "run-1",
    message: {
      role: "assistant",
      content: [{ type: "text", text: "Cursor says hi" }],
    },
  },
  {
    type: "thinking",
    agent_id: "cursor-agent-1",
    run_id: "run-1",
    text: "reasoning step",
  },
  {
    type: "tool_call",
    agent_id: "cursor-agent-1",
    run_id: "run-1",
    call_id: "c1",
    name: "read",
    status: "running",
    args: { path: "x" },
  },
];

interface FakeRun {
  cancels: number;
  stream(): AsyncGenerator<(typeof TURN_MESSAGES)[number]>;
  wait(): Promise<{ status: string }>;
  cancel(): Promise<void>;
}

interface FakeAgent {
  agentId: string;
  sent: string[];
  runs: FakeRun[];
  send(text: string): Promise<FakeRun>;
  close(): void;
}

function fakeSdk() {
  const createOptions: Array<Record<string, unknown>> = [];
  const agents: FakeAgent[] = [];

  function makeRun(): FakeRun {
    const run: FakeRun = {
      cancels: 0,
      async *stream() {
        for (const message of TURN_MESSAGES) {
          yield message;
        }
      },
      wait: () => Promise.resolve({ status: "finished" }),
      cancel() {
        run.cancels++;
        return Promise.resolve();
      },
    };
    return run;
  }

  const sdk = {
    Agent: {
      create(options: Record<string, unknown>) {
        createOptions.push(options);
        const agent: FakeAgent = {
          agentId: "cursor-agent-1",
          sent: [],
          runs: [],
          send(text: string) {
            agent.sent.push(text);
            const run = makeRun();
            agent.runs.push(run);
            return Promise.resolve(run);
          },
          close: () => {},
        };
        agents.push(agent);
        return Promise.resolve(agent);
      },
    },
  };
  return { sdk, createOptions, agents };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  // Minimal structural fake of the real SDK module surface; cast once here.
  const sdk = fakes.sdk as unknown as typeof CursorSdk;
  const driver = new CursorDriver(ctx, sdk);
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("cursor capabilities match the contract table", () => {
  assertEquals(CURSOR_CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: false,
    supportsPerToolDisable: false,
    supportsCustomToolApi: true,
    supportsPermissionCallback: false,
    nativeSessionStoreVerified: false,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native ref", async () => {
  const { driver, createOptions } = makeDriver();

  const { nativeRef } = await driver.createSession({
    workspacePath: "/ws",
    model: "composer-1",
  });

  assertEquals(nativeRef, "cursor-agent-1");
  assertEquals(createOptions.length, 1);
  const options = createOptions[0];
  const local = options.local as {
    cwd: string;
    customTools: Record<string, unknown>;
  };
  assertEquals(local.cwd, "/ws");
  // ADR-0007: the three EHT tools registered as customTools.
  assertEquals(Object.keys(local.customTools), [
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
  assertEquals(
    (options.model as { id: string }).id,
    "composer-1",
  );
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses, agents } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.prompt(nativeRef, "hello");

  assertEquals(agents[0].sent, ["hello"]);
  assertEquals(
    statuses.map((s) => s.status),
    ["running", "idle"],
  );
  assertEquals(streams.map((s) => s.category), [
    "userOutput",
    "thought",
    "toolCall",
  ]);
  assertEquals(streams[0].text, "Cursor says hi");
  assertEquals(streams[1].text, "reasoning step");
  assertStringIncludes(streams[2].text, "read");
});

Deno.test("resume throws descriptively because the native store is unverified (ADR-0001)", async () => {
  const { driver } = makeDriver();
  const session: Session = Object.freeze({
    id: "s1",
    provider: "cursor",
    workspace: Object.freeze({ path: "/ws" }),
    status: "idle",
    nativeRef: "native-ref-42",
    createdAt: "2026-08-18T00:00:00.000Z",
  });

  const err = await assertRejects(() => driver.resume(session), Error);
  assertStringIncludes(err.message, "unverified");
  assertStringIncludes(err.message, "ADR-0001");
});

Deno.test("Plan Mode and mid-session model switch are not offered", () => {
  const { driver } = makeDriver();
  const surface: AdapterDriver = driver;
  assertEquals(surface.setPlanMode, undefined);
  assertEquals(surface.setModel, undefined);
});

Deno.test("interrupt cancels the in-flight run", async () => {
  const { driver, agents } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // No in-flight run → descriptive error.
  const err = await assertRejects(() => driver.interrupt(nativeRef), Error);
  assertStringIncludes(err.message, "no active run");

  // With a run in flight, cancel() is the interrupt path. Simulate by
  // starting a prompt whose stream never ends, then interrupting.
  const agent = agents[0];
  const hang = makeHangingRun();
  agent.send = ((text: string) => {
    agent.sent.push(text);
    agent.runs.push(hang);
    return Promise.resolve(hang);
  }) as FakeAgent["send"];
  const prompting = driver.prompt(nativeRef, "long");
  await new Promise((r) => setTimeout(r, 20));
  await driver.interrupt(nativeRef);
  assertEquals(hang.cancels, 1);
  await prompting.catch(() => {}); // cancelled run rejects the turn
});

function makeHangingRun(): FakeRun {
  // Cancel terminates the stream and settles wait() as cancelled — mirrors
  // the real Run.cancel() contract so the driver's prompt loop unwinds.
  const gate = Promise.withResolvers<void>();
  const run: FakeRun = {
    cancels: 0,
    stream: async function* () {
      await gate.promise; // ends (without yielding) once cancelled
      // satisfies the generator contract without ever yielding
      if (run.cancels < 0) yield TURN_MESSAGES[0];
    },
    wait: async () => {
      await gate.promise;
      return { status: "cancelled" };
    },
    cancel() {
      run.cancels++;
      gate.resolve();
      return Promise.resolve();
    },
  };
  return run;
}

Deno.test("descriptive drift error when the SDK lacks Agent.create", async () => {
  const { ctx } = fakeCtx();
  const driver = new CursorDriver(ctx, {} as unknown as typeof CursorSdk);
  const err = await assertRejects(
    () => driver.createSession({ workspacePath: "/ws" }),
    Error,
  );
  assertStringIncludes(err.message, "SDK drift");
});

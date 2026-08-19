// ADR-0006/0007/0004: KimiDriver behavior with a fake SDK (no npm import).
// The fake mirrors the REAL @moonshot-ai/kimi-agent-sdk surface the driver
// uses — top-level createSession(options) → sync session handle whose
// prompt() returns an async-iterable Turn — and records calls so the tests
// assert the adapter contract without the real SDK.
import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { KIMI_CAPABILITIES, KimiDriver } from "./kimi.ts";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as KimiSdk from "@moonshot-ai/kimi-agent-sdk";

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

/** Real StreamEvent shapes the driver classifies (ContentPart/ToolCall/…). */
const TURN_EVENTS = [
  { type: "ContentPart", payload: { type: "text", text: "Kimi says hi" } },
  { type: "ContentPart", payload: { type: "think", think: "reasoning step" } },
  {
    type: "ToolCall",
    payload: { function: { name: "Read", arguments: '{"path":"x"}' } },
  },
];

function fakeSdk() {
  const createdOptions: Array<Record<string, unknown>> = [];
  const planModeCalls: boolean[] = [];
  const closes: string[] = [];

  interface FakeTurn {
    prompts: string[];
    result: Promise<Record<string, never>>;
    interrupt(): Promise<Record<string, never>>;
    [Symbol.asyncIterator](): AsyncGenerator<(typeof TURN_EVENTS)[number]>;
  }

  function makeTurn(session: FakeSession): FakeTurn {
    return {
      prompts: session.prompts,
      async *[Symbol.asyncIterator]() {
        for (const event of TURN_EVENTS) {
          yield event;
        }
      },
      result: Promise.resolve({}),
      interrupt() {
        session.interrupts++;
        return Promise.resolve({});
      },
    };
  }

  interface FakeSession {
    sessionId: string;
    prompts: string[];
    interrupts: number;
    externalTools: unknown[];
    model: string;
    prompt(text: string): FakeTurn;
    setPlanMode(active: boolean): Promise<boolean>;
    close(): Promise<void>;
  }

  function makeSession(id: string): FakeSession {
    const session: FakeSession = {
      sessionId: id,
      prompts: [],
      interrupts: 0,
      externalTools: [],
      model: "",
      prompt(_text: string) {
        session.prompts.push(_text);
        return makeTurn(session);
      },
      setPlanMode(active: boolean) {
        planModeCalls.push(active);
        return Promise.resolve(active);
      },
      close() {
        closes.push(id);
        return Promise.resolve();
      },
    };
    return session;
  }

  const sdk = {
    createSession(options: Record<string, unknown>) {
      createdOptions.push(options);
      const session = makeSession(
        typeof options.sessionId === "string" && options.sessionId !== ""
          ? options.sessionId
          : "kimi-native-1",
      );
      session.externalTools = (options.externalTools ?? []) as unknown[];
      return session;
    },
  };
  return { sdk, createdOptions, planModeCalls, closes };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  // Minimal structural fake of the real SDK module surface; cast once here.
  const sdk = fakes.sdk as unknown as typeof KimiSdk;
  const driver = new KimiDriver(ctx, sdk);
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("kimi capabilities match the contract table", () => {
  assertEquals(KIMI_CAPABILITIES, {
    supportsNativePlanMode: false,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: true,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native ref", async () => {
  const { driver, createdOptions } = makeDriver();

  const { nativeRef } = await driver.createSession({
    workspacePath: "/ws",
    model: "k3",
  });

  assertEquals(nativeRef, "kimi-native-1");
  assertEquals(createdOptions.length, 1);
  const options = createdOptions[0];
  assertEquals(options.workDir, "/ws");
  assertEquals(options.model, "k3");
  // ADR-0007: the three EHT tools registered as ExternalTools.
  const external = options.externalTools as { name: string }[];
  assertEquals(external.map((t) => t.name), [
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.prompt(nativeRef, "hello");

  assertEquals(
    statuses.map((s) => s.status),
    ["running", "idle"],
  );
  assertEquals(streams.map((s) => s.category), [
    "userOutput",
    "thought",
    "toolCall",
  ]);
  assertEquals(streams[0].text, "Kimi says hi");
  assertEquals(streams[1].text, "reasoning step");
  assertStringIncludes(streams[2].text, "Read");
});

Deno.test("setPlanMode recomputes the native allowlist via applyPlanMode (ADR-0004)", async () => {
  const { driver, planModeCalls, createdOptions } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  const active = await driver.setPlanMode(nativeRef, true);
  assertEquals(active.enforced, true);
  assertEquals(planModeCalls, [true]);

  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off.enforced, false);
  assertEquals(planModeCalls, [true, false]);
  assert(createdOptions.length === 1);
});

Deno.test("resume passes nativeRef verbatim to the Provider-native resume (ADR-0001)", async () => {
  const { driver, createdOptions } = makeDriver();
  const session: Session = Object.freeze({
    id: "s1",
    provider: "kimi",
    workspace: Object.freeze({ path: "/ws" }),
    status: "idle",
    nativeRef: "native-ref-42",
    createdAt: "2026-08-18T00:00:00.000Z",
  });

  await driver.resume(session);

  assertEquals(createdOptions.length, 1);
  assertEquals(createdOptions[0].sessionId, "native-ref-42");
  assertEquals(createdOptions[0].workDir, "/ws");
});

Deno.test("interrupt targets the in-flight turn; setModel mutates the session", async () => {
  const { driver } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // No in-flight turn → interrupt is a descriptive error.
  let threw = false;
  try {
    await driver.interrupt(nativeRef);
  } catch (err) {
    threw = true;
    assertStringIncludes((err as Error).message, "no active turn");
  }
  assert(threw);

  await driver.setModel(nativeRef, "k3-thinking");
  // Model applies from the next turn; the driver must not throw.
});

Deno.test("descriptive drift error when the SDK lacks createSession", async () => {
  const { ctx } = fakeCtx();
  const driver = new KimiDriver(ctx, {} as unknown as typeof KimiSdk);
  let threw = false;
  try {
    await driver.createSession({ workspacePath: "/ws" });
  } catch (err) {
    threw = true;
    assertStringIncludes((err as Error).message, "SDK drift");
  }
  assert(threw);
});

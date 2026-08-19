// ADR-0006/0007/0004/0001: MastraDriver behavior with a fake SDK (no npm
// import). The fake mirrors the REAL @mastra/core surface the driver uses —
// createCodingAgent(config) → Agent with stream(messages, {abortSignal,
// activeTools}) → {fullStream, text, error}. Mastra has
// nativeSessionStoreVerified=false (ADR-0001), so resume must throw
// descriptively.
import {
  assert,
  assertEquals,
  assertRejects,
  assertStringIncludes,
} from "@std/assert";
import { MASTRA_CAPABILITIES, MastraDriver } from "./mastra.ts";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as MastraCodingAgent from "@mastra/core/coding-agent";
import type * as MastraTools from "@mastra/core/tools";

/** The driver-visible union of the two SDK modules (MastraSdkModules). */
interface FakeSdkModules {
  codingAgent: unknown;
  tools: unknown;
}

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

/** Real chunk shapes the driver classifies. */
const TURN_CHUNKS = [
  { type: "text-delta", payload: { text: "Mastra says hi" } },
  { type: "reasoning-delta", payload: { text: "reasoning step" } },
  { type: "tool-call", payload: { toolName: "read_file", args: { p: "x" } } },
];

interface FakeStreamCall {
  messages: unknown;
  options: { abortSignal?: AbortSignal; activeTools?: string[] };
}

interface FakeAgent {
  calls: FakeStreamCall[];
  stream(
    messages: unknown,
    options: { abortSignal?: AbortSignal; activeTools?: string[] },
  ): Promise<{
    fullStream: AsyncIterable<(typeof TURN_CHUNKS)[number]>;
    text: Promise<string>;
    error: Promise<undefined>;
  }>;
}

function fakeSdk() {
  const agentConfigs: Array<Record<string, unknown>> = [];
  const agents: FakeAgent[] = [];
  const createdTools: Array<{ id: string; description: string }> = [];

  const sdk: FakeSdkModules = {
    codingAgent: {
      createCodingAgent(config: Record<string, unknown>) {
        agentConfigs.push(config);
        const agent: FakeAgent = {
          calls: [],
          stream(messages, options) {
            // The real SDK snapshots the message list at call time; mirror
            // that — the driver now passes its live history array and pushes
            // the assistant reply after the stream settles.
            agent.calls.push({
              messages: [...(messages as unknown[])],
              options,
            });
            const chunks = TURN_CHUNKS;
            return Promise.resolve({
              fullStream: (async function* () {
                for (const chunk of chunks) {
                  if (options.abortSignal?.aborted) return;
                  yield chunk;
                }
              })(),
              text: Promise.resolve("Mastra says hi"),
              error: Promise.resolve(undefined),
            });
          },
        };
        agents.push(agent);
        return agent;
      },
    },
    tools: {
      createTool(opts: { id: string; description: string }) {
        createdTools.push({ id: opts.id, description: opts.description });
        return opts;
      },
    },
  };
  return { sdk, agentConfigs, agents, createdTools };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  // Minimal structural fake of the real SDK modules; cast once here.
  const sdk = fakes.sdk as unknown as {
    codingAgent: typeof MastraCodingAgent;
    tools: typeof MastraTools;
  };
  const driver = new MastraDriver(ctx, sdk);
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("mastra capabilities match the contract table", () => {
  assertEquals(MASTRA_CAPABILITIES, {
    supportsNativePlanMode: true,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: false,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native ref", async () => {
  const { driver, agentConfigs, createdTools } = makeDriver();

  const { nativeRef } = await driver.createSession({
    workspacePath: "/ws",
    model: "anthropic/claude-opus-4-5",
  });

  assertEquals(typeof nativeRef, "string");
  assert(nativeRef.length > 0);
  assertEquals(agentConfigs.length, 1);
  assertEquals(agentConfigs[0].basePath, "/ws");
  assertEquals(agentConfigs[0].model, "anthropic/claude-opus-4-5");
  // ADR-0007: the three EHT tools registered via createTool.
  assertEquals(createdTools.map((t) => t.id), [
    "eht_html",
    "eht_question",
    "eht_plan",
  ]);
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses, agents } = makeDriver();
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
  assertEquals(streams[0].text, "Mastra says hi");
  assertEquals(streams[1].text, "reasoning step");
  assertStringIncludes(streams[2].text, "read_file");
  // Driver-side history accumulation: user turn + assistant reply.
  const messages = agents[0].calls[0].messages as { role: string }[];
  assertEquals(messages.map((m) => m.role), ["user"]);
});

Deno.test("setPlanMode enforces via the per-stream activeTools allowlist (ADR-0004)", async () => {
  const { driver, agents } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  const active = await driver.setPlanMode(nativeRef, true);
  assertEquals(active.enforced, true);

  await driver.prompt(nativeRef, "plan something");
  const allowlist = agents[0].calls[0].options.activeTools!;
  // Native submit_plan and write-class tools are gone; eht_plan stays.
  assert(allowlist.includes("eht_plan"));
  assert(!allowlist.includes("submit_plan"));
  assert(!allowlist.includes("write_file"));
  assert(!allowlist.includes("bash"));

  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off.enforced, false);
  await driver.prompt(nativeRef, "back to normal");
  assertEquals(agents[0].calls[1].options.activeTools, undefined);
});

Deno.test("resume throws descriptively because the native store is unverified (ADR-0001)", async () => {
  const { driver } = makeDriver();
  const session: Session = Object.freeze({
    id: "s1",
    provider: "mastra",
    workspace: Object.freeze({ path: "/ws" }),
    status: "idle",
    nativeRef: "native-ref-42",
    createdAt: "2026-08-18T00:00:00.000Z",
  });

  const err = await assertRejects(() => driver.resume(session), Error);
  assertStringIncludes(err.message, "unverified");
  assertStringIncludes(err.message, "ADR-0001");
});

Deno.test("interrupt aborts the in-flight stream; setModel rebuilds the agent", async () => {
  const { driver, agents, agentConfigs } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // No in-flight turn → descriptive error.
  const err = await assertRejects(() => driver.interrupt(nativeRef), Error);
  assertStringIncludes(err.message, "no active turn");

  await driver.setModel(nativeRef, "openai/gpt-5");
  assertEquals(agentConfigs.length, 2); // agent rebuilt with the new model
  assertEquals(agentConfigs[1].model, "openai/gpt-5");
  assert(agents.length === 2);
});

Deno.test("descriptive drift error when createCodingAgent is missing", async () => {
  const { ctx } = fakeCtx();
  const fakes = fakeSdk();
  const broken = {
    codingAgent: {},
    tools: fakes.sdk.tools,
  } as unknown as {
    codingAgent: typeof MastraCodingAgent;
    tools: typeof MastraTools;
  };
  const driver = new MastraDriver(ctx, broken);
  const err = await assertRejects(
    () => driver.createSession({ workspacePath: "/ws" }),
    Error,
  );
  assertStringIncludes(err.message, "SDK drift");
});

Deno.test("a failed overlapping turn removes its own message, not the latest", async () => {
  const { ctx, statuses } = fakeCtx();
  const calls: Array<Array<{ role: string; content: string }>> = [];
  let failFirst: ((err: Error) => void) | undefined;
  const agent = {
    stream(messages: unknown, _options: unknown) {
      calls.push([...(messages as Array<{ role: string; content: string }>)]);
      if (calls.length === 1) {
        // The first turn hangs until the test fails it.
        const gate = Promise.withResolvers<never>();
        failFirst = (err) => gate.reject(err);
        return Promise.resolve({
          fullStream: (async function* () {
            await gate.promise;
            yield* [];
          })(),
          text: Promise.resolve(""),
          // Never rejects (the for-await throws first); keeps the test free
          // of unhandled rejections.
          error: gate.promise.catch((err: unknown) => err),
        });
      }
      return Promise.resolve({
        fullStream: (async function* () {
          yield* [];
        })(),
        text: Promise.resolve("reply"),
        error: Promise.resolve(undefined),
      });
    },
  };
  const sdk = {
    codingAgent: { createCodingAgent: () => agent },
    tools: { createTool: (opts: unknown) => opts },
  } as unknown as {
    codingAgent: typeof MastraCodingAgent;
    tools: typeof MastraTools;
  };
  const driver = new MastraDriver(ctx, sdk);
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // Turn A goes in flight; turn B overlaps and succeeds first.
  const first = driver.prompt(nativeRef, "first");
  await driver.prompt(nativeRef, "second");
  failFirst!(new Error("boom"));
  await assertRejects(() => first, Error, "boom");

  // The failed turn dropped only its own user message: turn B's pair is
  // intact, and the next call sees [userB, assistantB, userC].
  await driver.prompt(nativeRef, "third");
  assertEquals(
    calls[2].map((m) => `${m.role}:${m.content}`),
    ["user:second", "assistant:reply", "user:third"],
  );
  assert(statuses.some((s) => s.ref === nativeRef && s.status === "error"));
});

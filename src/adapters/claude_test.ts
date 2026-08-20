// ADR-0006/0007/0004: ClaudeDriver behavior with a fake SDK (no npm import).
// The fake is a minimal structural stand-in for the real
// @anthropic-ai/claude-agent-sdk surface the driver calls (query,
// createSdkMcpServer, tool + Query control methods), cast once at the
// driver boundary; it records registrations and control calls so the tests
// can assert the adapter contract.
import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { CLAUDE_CAPABILITIES, ClaudeDriver } from "./claude.ts";
import type { HostContext, StreamEvent } from "./host_kit.ts";
import type { Session, SessionStatus, ToolSpec } from "../types.ts";
import type * as ClaudeSdk from "@anthropic-ai/claude-agent-sdk";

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

/** Options the driver passes to sdk.query() (mirrors the real Options fields used). */
interface FakeQueryOptions {
  cwd?: string;
  env?: Record<string, string>;
  mcpServers?: Record<string, unknown>;
  model?: string;
  resume?: string;
  allowedTools?: string[];
}

interface FakeQueryArgs {
  prompt: unknown;
  options: FakeQueryOptions;
}

interface FakeMcpServerConfig {
  name: string;
  tools: Array<{ name: string; handler: unknown }>;
}

const INIT = { type: "system", subtype: "init", session_id: "claude-native-1" };
const TURN = [
  {
    type: "assistant",
    message: {
      content: [
        { type: "text", text: "Hello user" },
        { type: "thinking", thinking: "pondering" },
        { type: "tool_use", name: "Read", input: { file_path: "x.ts" } },
      ],
    },
  },
  { type: "result", subtype: "success" },
];

function fakeSdk() {
  const queries: FakeQueryArgs[] = [];
  const mcpServerConfigs: FakeMcpServerConfig[] = [];
  const registeredToolNames: string[] = [];
  const controls = { interrupt: 0, close: 0, setModel: [] as string[] };
  const sdk = {
    tool: (
      name: string,
      _desc: string,
      _schema: unknown,
      handler: unknown,
    ) => {
      registeredToolNames.push(name);
      return { name, handler };
    },
    createSdkMcpServer: (config: FakeMcpServerConfig) => {
      mcpServerConfigs.push(config);
      return config;
    },
    query: (args: FakeQueryArgs) => {
      queries.push(args);
      const messages = [INIT, ...TURN];
      let index = 0;
      return {
        [Symbol.asyncIterator]() {
          return {
            next: (): Promise<IteratorResult<unknown>> =>
              Promise.resolve(
                index < messages.length
                  ? { value: messages[index++], done: false }
                  : { value: undefined, done: true },
              ),
          };
        },
        interrupt: () => {
          controls.interrupt++;
          return Promise.resolve(undefined);
        },
        close: () => {
          controls.close++;
        },
        setModel: (model: string) => {
          controls.setModel.push(model);
          return Promise.resolve();
        },
      };
    },
  };
  return { sdk, queries, mcpServerConfigs, registeredToolNames, controls };
}

function makeDriver() {
  const fakes = fakeSdk();
  const { ctx, streams, statuses, tools } = fakeCtx();
  const driver = new ClaudeDriver(
    ctx,
    // Minimal structural fake of the real SDK surface, cast once (contract).
    fakes.sdk as unknown as typeof ClaudeSdk,
    { ANTHROPIC_API_KEY: "sk-ant-test" },
  );
  return { driver, ...fakes, streams, statuses, tools };
}

Deno.test("claude capabilities match the contract table", () => {
  assertEquals(CLAUDE_CAPABILITIES, {
    supportsNativePlanMode: true,
    supportsMidSessionModelSwitch: true,
    supportsPerToolDisable: true,
    supportsCustomToolApi: true,
    supportsPermissionCallback: true,
    nativeSessionStoreVerified: true,
  });
});

Deno.test("createSession registers ehtTools natively and returns the native session id", async () => {
  const { driver, queries, mcpServerConfigs, registeredToolNames } =
    makeDriver();

  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // ctx.ehtTools registered via the SDK custom-tool API (ADR-0007).
  assertEquals(registeredToolNames, ["eht_html", "eht_question", "eht_plan"]);
  assertEquals(mcpServerConfigs.length, 1);
  assertEquals(mcpServerConfigs[0].name, "eht");
  // nativeRef is the Provider-native session id from the init message.
  assertEquals(nativeRef, "claude-native-1");
  // cwd + auth env flow into the query options.
  assertEquals(queries[0].options.cwd, "/ws");
  assertEquals(queries[0].options.env, {
    ANTHROPIC_API_KEY: "sk-ant-test",
  });
  assertEquals(typeof queries[0].options.mcpServers!.eht, "object");

  const handler = mcpServerConfigs[0].tools[0].handler as (
    input: unknown,
  ) => Promise<unknown>;
  assertEquals(await handler({}), {
    content: [{ type: "text", text: JSON.stringify({ ok: true }) }],
  });
});

Deno.test("prompt streams categorized chunks and transitions running→idle", async () => {
  const { driver, streams, statuses } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.prompt(nativeRef, "hi");

  assertEquals(streams, [
    { sessionRef: nativeRef, category: "userOutput", text: "Hello user" },
    { sessionRef: nativeRef, category: "thought", text: "pondering" },
    {
      sessionRef: nativeRef,
      category: "toolCall",
      text: 'Read {"file_path":"x.ts"}',
    },
  ]);
  assertEquals(statuses, [
    { ref: nativeRef, status: "running" },
    { ref: nativeRef, status: "idle" },
  ]);
});

Deno.test("setPlanMode recomputes the native allowlist via applyPlanMode (ADR-0004)", async () => {
  const { driver, queries } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });
  const before = queries.length;

  const on = await driver.setPlanMode(nativeRef, true);

  assertEquals(on.enforced, true);
  assertEquals(on.deniedTools, []);
  // The allowlist is re-registered natively on a fresh query that natively
  // resumes the session (ADR-0001 continuity).
  assertEquals(queries.length, before + 1);
  const allowlist = queries.at(-1)!.options.allowedTools!;
  assert(!allowlist.includes("Bash"), "write-class tools removed");
  assert(!allowlist.includes("Write"), "write-class tools removed");
  assert(!allowlist.includes("ExitPlanMode"), "native plan tool replaced");
  assert(allowlist.includes("Read"), "read-class tools kept");
  assert(allowlist.includes("mcp__eht__eht_plan"), "EHT plan tool injected");
  assertEquals(queries.at(-1)!.options.resume, nativeRef);

  // Deactivating restores the unrestricted tool set.
  const off = await driver.setPlanMode(nativeRef, false);
  assertEquals(off.enforced, false);
  assertEquals(queries.at(-1)!.options.allowedTools, undefined);
});

Deno.test("setPlanMode during an in-flight prompt restarts after the turn settles", async () => {
  const { ctx } = fakeCtx();
  // Controllable fake query: yields the init message, then only messages
  // the test pushes; drains the driver's PromptStream so pushed user
  // messages are recorded per query.
  interface FakeLive {
    options: FakeQueryOptions;
    received: unknown[];
    push(message: unknown): void;
  }
  const lives: FakeLive[] = [];
  const sdk = {
    tool: (name: string, _d: string, _s: unknown, handler: unknown) => ({
      name,
      handler,
    }),
    createSdkMcpServer: (config: FakeMcpServerConfig) => config,
    query: (args: FakeQueryArgs) => {
      const pending: unknown[] = [INIT];
      let notify: (() => void) | undefined;
      const live: FakeLive = {
        options: args.options,
        received: [],
        push(message) {
          pending.push(message);
          notify?.();
        },
      };
      lives.push(live);
      (async () => {
        for await (const message of args.prompt as AsyncIterable<unknown>) {
          live.received.push(message);
        }
      })();
      return {
        [Symbol.asyncIterator]() {
          return {
            next: (): Promise<IteratorResult<unknown>> => {
              const queued = pending.shift();
              if (queued !== undefined) {
                return Promise.resolve({ value: queued, done: false });
              }
              const { promise, resolve } = Promise.withResolvers<
                IteratorResult<unknown>
              >();
              notify = () => {
                notify = undefined;
                const value = pending.shift();
                resolve(
                  value === undefined
                    ? { value: undefined, done: true }
                    : { value, done: false },
                );
              };
              return promise;
            },
          };
        },
        close: () => {},
      };
    },
  };
  const driver = new ClaudeDriver(
    ctx,
    // Same structural-fake contract as fakeSdk(); cast once at the boundary.
    sdk as unknown as typeof ClaudeSdk,
    { ANTHROPIC_API_KEY: "sk-ant-test" },
  );
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  // Start a turn that stays in flight (init consumed; nothing else queued),
  // then request Plan Mode while the turn is running.
  const promptDone = driver.prompt(nativeRef, "hello");
  const planDone = driver.setPlanMode(nativeRef, true);
  await Promise.resolve();
  await Promise.resolve();
  // The restart must queue behind the turn: still one live query.
  assertEquals(lives.length, 1);

  // Settle the turn; the restart runs only after prompt() settles.
  lives[0].push({ type: "result", subtype: "success" });
  await promptDone;
  await planDone;
  assertEquals(lives.length, 2);
  assertEquals(lives[1].options.resume, nativeRef);
  // The user message reached the original query — not dropped mid-turn.
  assertEquals(lives[0].received.length, 1);
  assertEquals(
    (lives[0].received[0] as { message: { content: string } }).message
      .content,
    "hello",
  );
  await driver.dispose();
});

Deno.test("resume passes nativeRef verbatim to the Provider-native resume (ADR-0001)", async () => {
  const { driver, queries } = makeDriver();
  const session: Session = {
    id: "s1",
    provider: "claude",
    workspace: { path: "/ws" },
    status: "idle",
    nativeRef: "claude-store-ref-42",
    createdAt: new Date(0).toISOString(),
  };

  await driver.resume(session);

  const last = queries.at(-1)!;
  assertEquals(last.options.resume, "claude-store-ref-42");
  assertEquals(last.options.cwd, "/ws");
});

Deno.test("interrupt and setModel reach the SDK query control methods", async () => {
  const { driver, controls } = makeDriver();
  const { nativeRef } = await driver.createSession({ workspacePath: "/ws" });

  await driver.interrupt(nativeRef);
  await driver.setModel(nativeRef, "claude-opus-4");

  assertEquals(controls.interrupt, 1);
  assertEquals(controls.setModel, ["claude-opus-4"]);
});

Deno.test("descriptive drift error when the SDK lacks query()", async () => {
  const { ctx } = fakeCtx();
  const driver = new ClaudeDriver(ctx, {} as unknown as typeof ClaudeSdk);

  let caught: unknown;
  try {
    await driver.createSession({ workspacePath: "/ws" });
  } catch (err) {
    caught = err;
  }
  assert(caught instanceof Error);
  assertStringIncludes(caught.message, "SDK drift");
  assertStringIncludes(caught.message, "query()");
});

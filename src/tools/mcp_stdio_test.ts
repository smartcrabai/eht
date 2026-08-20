import { assert, assertEquals, assertRejects } from "@std/assert";
import { createEhtPlanTool } from "../plan_mode.ts";
import { createHtmlTool, createQuestionTool } from "./eht_tools.ts";
import { EhtMcpServer, serveMcpStdio } from "./mcp_server.ts";
import { bridgeSynced, bridgeTools, callBridge } from "./mcp_stdio.ts";

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const sleep = (ms: number): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<void>();
  setTimeout(resolve, ms);
  return promise;
};

type Message = Record<string, unknown>;

/** In-memory stdio pair driving serveMcpStdio; every server frame lands in `received`. */
function makeHarness(
  server = new EhtMcpServer(),
  opts: { keepaliveMs?: number } = {},
) {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const stdin = new ReadableStream<Uint8Array>({
    start(c) {
      controller = c;
    },
  });
  const received: Message[] = [];
  const stdout = new WritableStream<Uint8Array>({
    write(chunk) {
      received.push(JSON.parse(decoder.decode(chunk)) as Message);
    },
  });
  const handle = serveMcpStdio(server, { stdin, stdout, ...opts });
  return {
    peer: handle.peer,
    received,
    send(msg: Message): void {
      controller.enqueue(encoder.encode(JSON.stringify(msg) + "\n"));
    },
    async waitFor(
      pred: (msgs: Message[]) => boolean,
      ms = 2_000,
    ): Promise<void> {
      const deadline = Date.now() + ms;
      while (!pred(received)) {
        if (Date.now() > deadline) {
          throw new Error(
            `timed out waiting; received: ${JSON.stringify(received)}`,
          );
        }
        await sleep(5);
      }
    },
    async close(): Promise<void> {
      controller.close();
      await handle.done;
    },
  };
}

Deno.test("serveMcpStdio answers initialize with the MCP handshake shape", async () => {
  const h = makeHarness();
  h.send({
    id: 1,
    method: "initialize",
    params: {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "cline", version: "1.0.0" },
    },
  });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));
  assertEquals(h.received[0], {
    id: 1,
    result: {
      protocolVersion: "2025-06-18",
      capabilities: { tools: {} },
      serverInfo: { name: "eht", version: "0.1.0" },
    },
  });
  await h.close();
});

Deno.test("serveMcpStdio answers ping with an empty result", async () => {
  const h = makeHarness();
  h.send({ id: 7, method: "ping" });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 7));
  assertEquals(h.received[0], { id: 7, result: {} });
  await h.close();
});

Deno.test("serveMcpStdio tools/list returns the three registered EHT tools", async () => {
  const server = new EhtMcpServer();
  server.register(createHtmlTool(() => {}));
  server.register(createQuestionTool(() => Promise.resolve("answer")));
  server.register(createEhtPlanTool(() => {}));
  const h = makeHarness(server);
  h.send({ id: 1, method: "tools/list" });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));
  const result = (h.received[0] as { result: { tools: Message[] } }).result;
  assertEquals(
    result.tools.map((t) => t.name),
    ["eht_html", "eht_question", "eht_plan"],
  );
  for (const tool of result.tools) {
    assertEquals(typeof tool.description, "string");
    assert(tool.inputSchema !== undefined);
  }
  await h.close();
});

Deno.test("serveMcpStdio tools/call routes to the spec and wraps the result as MCP content", async () => {
  const server = new EhtMcpServer();
  server.register({
    name: "echo",
    description: "echo the input",
    inputSchema: { type: "object" },
    execute: (input) => Promise.resolve({ got: input }),
  });
  const h = makeHarness(server);
  h.send({
    id: 1,
    method: "tools/call",
    params: { name: "echo", arguments: { a: 1 } },
  });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));
  assertEquals(h.received[0], {
    id: 1,
    result: {
      content: [{ type: "text", text: JSON.stringify({ got: { a: 1 } }) }],
    },
  });
  await h.close();
});

Deno.test("serveMcpStdio tools/call on an unknown tool returns isError content", async () => {
  const h = makeHarness();
  h.send({
    id: 1,
    method: "tools/call",
    params: { name: "nope", arguments: {} },
  });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));
  const result = (h.received[0] as {
    result: { isError: boolean; content: { type: string; text: string }[] };
  }).result;
  assertEquals(result.isError, true);
  assertEquals(result.content[0].type, "text");
  assert(result.content[0].text.includes("Unknown tool: nope"));
  await h.close();
});

Deno.test("serveMcpStdio ignores notifications/initialized and unknown methods get -32601", async () => {
  const h = makeHarness();
  h.send({ method: "notifications/initialized" }); // no response expected
  h.send({ id: 5, method: "resources/list" });
  await h.waitFor((msgs) => msgs.some((m) => m.id === 5));
  assertEquals(h.received.length, 1); // the notification produced nothing
  assertEquals(h.received[0], {
    id: 5,
    error: { code: -32601, message: "Method not found: resources/list" },
  });
  await h.close();
});

Deno.test("serveMcpStdio echoes the client's _meta.progressToken in progress pings", async () => {
  const server = new EhtMcpServer();
  const { promise: gate, resolve: release } = Promise.withResolvers<void>();
  server.register({
    name: "slow",
    description: "a slow tool",
    inputSchema: { type: "object" },
    execute: async () => {
      await gate;
      return "done";
    },
  });
  const h = makeHarness(server, { keepaliveMs: 10 });

  h.send({
    id: 1,
    method: "tools/call",
    params: {
      name: "slow",
      arguments: {},
      _meta: { progressToken: "tok-1" },
    },
  });
  await h.waitFor((msgs) =>
    msgs.filter((m) => m.method === "notifications/progress").length >= 2
  );
  release();
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));

  const progressOf = (msgs: Message[]) =>
    msgs.filter((m) => m.method === "notifications/progress");
  const progress = progressOf(h.received);
  for (const p of progress) {
    assertEquals(
      (p.params as { progressToken: unknown }).progressToken,
      "tok-1",
    );
    assertEquals(typeof (p.params as { progress: unknown }).progress, "number");
  }
  const response = h.received.find((m) => m.id === 1);
  assertEquals(response, {
    id: 1,
    result: { content: [{ type: "text", text: JSON.stringify("done") }] },
  });

  // Keepalive stops once execute settles: no further progress frames.
  const atSettle = progress.length;
  await sleep(50);
  assertEquals(progressOf(h.received).length, atSettle);
  await h.close();
});

Deno.test("serveMcpStdio sends no progress pings without a client progressToken", async () => {
  const server = new EhtMcpServer();
  const { promise: gate, resolve: release } = Promise.withResolvers<void>();
  server.register({
    name: "slow",
    description: "a slow tool",
    inputSchema: { type: "object" },
    execute: async () => {
      await gate;
      return "done";
    },
  });
  const h = makeHarness(server, { keepaliveMs: 10 });
  h.send({
    id: 1,
    method: "tools/call",
    params: { name: "slow", arguments: {} },
  });
  await sleep(50); // several keepalive intervals pass with no token
  release();
  await h.waitFor((msgs) => msgs.some((m) => m.id === 1));
  assertEquals(
    h.received.filter((m) => m.method === "notifications/progress"),
    [],
  );
  await h.close();
});

Deno.test("serveMcpStdio accepts string request ids (JSON-RPC 2.0)", async () => {
  const h = makeHarness();
  h.send({ id: "abc-1", method: "ping" });
  await h.waitFor((msgs) => msgs.some((m) => m.id === "abc-1"));
  assertEquals(h.received[0], { id: "abc-1", result: {} });
  await h.close();
});

Deno.test("callBridge resolves with the bridge result on 200", async () => {
  const restore = stubFetch(() => ({
    status: 200,
    text: JSON.stringify({ result: { rendered: 2 } }),
  }));
  try {
    const result = await callBridge(
      { url: "http://bridge.test/tool", token: "t" },
      "eht_html",
      { blocks: [] },
    );
    assertEquals(result, { rendered: 2 });
  } finally {
    restore();
  }
});

Deno.test("callBridge rejects with the bridge error message on non-200", async () => {
  const restore = stubFetch(() => ({
    status: 500,
    text: JSON.stringify({ error: "unknown tool" }),
  }));
  try {
    const err = await assertRejects(
      () =>
        callBridge({ url: "http://bridge.test/tool", token: "t" }, "nope", {}),
      Error,
      "unknown tool",
    );
    assertEquals(err.message, "unknown tool");
  } finally {
    restore();
  }
});

Deno.test("callBridge falls back to the HTTP status on a non-JSON error body", async () => {
  const restore = stubFetch(() => ({ status: 502, text: "Bad Gateway" }));
  try {
    const err = await assertRejects(
      () =>
        callBridge(
          { url: "http://bridge.test/tool", token: "t" },
          "eht_html",
          {},
        ),
      Error,
      "tool bridge HTTP 502",
    );
    assertEquals(err.message, "tool bridge HTTP 502");
  } finally {
    restore();
  }
});

Deno.test("bridgeTools forwards the full plan input to the bridge", async () => {
  const original = globalThis.fetch;
  let sent: unknown;
  globalThis.fetch = ((_input, init) => {
    sent = JSON.parse(String(init?.body));
    return Promise.resolve(
      new Response(JSON.stringify({ result: { choice: 2, label: "ship" } })),
    );
  }) as typeof fetch;
  try {
    const input = {
      title: "Plan",
      html: "<p>Plan</p>",
      options: ["one", "ship", "three", "four", "five"],
      choice: 2,
    };
    const tool = bridgeTools({ url: "http://bridge.test/tool", token: "t" })
      .find((spec) => spec.name === "eht_plan")!;
    assertEquals(await tool.execute(input), { choice: 2, label: "ship" });
    assertEquals((sent as { input: unknown }).input, input);
  } finally {
    globalThis.fetch = original;
  }
});

Deno.test("bridgeSynced surfaces bridge rejections as tool errors", async () => {
  const tool = bridgeSynced(
    createHtmlTool,
    () => Promise.reject(new Error("bridge down")),
  );
  const err = await assertRejects(
    () => tool.execute({ blocks: [gridBlock(0)] }),
    Error,
    "bridge down",
  );
  assertEquals(err.message, "bridge down");
});

Deno.test("bridgeSynced concurrent executions never cross-return results", async () => {
  // Regression: a shared slot let a second execution overwrite the first
  // execution's pending bridge call, so both callers got the later result.
  const gates: Array<PromiseWithResolvers<unknown>> = [];
  const tool = bridgeSynced(createHtmlTool, (blocks) => {
    const gate = Promise.withResolvers<unknown>();
    gates.push(gate);
    return gate.promise.then(() => `result-${blocks.length}`);
  });
  const one = tool.execute({ blocks: [gridBlock(0)] });
  const two = tool.execute({ blocks: [gridBlock(0), gridBlock(1)] });
  await sleep(10); // both bridge calls started
  assertEquals(gates.length, 2);
  gates[1].resolve(undefined);
  gates[0].resolve(undefined);
  assertEquals(await one, "result-1");
  assertEquals(await two, "result-2");
});

/** Minimal valid GridBlock input at column `col`. */
function gridBlock(col: number) {
  return {
    row: 0,
    col,
    colSpan: 1,
    rowSpan: 1,
    contentType: "text",
    content: "x",
  };
}

/** Replace globalThis.fetch for one test; returns a restore function. */
function stubFetch(
  respond: () => { status: number; text: string },
): () => void {
  const original = globalThis.fetch;
  globalThis.fetch = (() => {
    const { status, text } = respond();
    return Promise.resolve(new Response(text, { status }));
  }) as typeof fetch;
  return () => {
    globalThis.fetch = original;
  };
}

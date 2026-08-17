import { assert, assertEquals, assertRejects } from "@std/assert";
import type { ToolSpec } from "../types.ts";
import { EhtMcpServer, withProgressKeepalive } from "./mcp_server.ts";

const spec = (
  name: string,
  execute: ToolSpec["execute"] = async () => name,
): ToolSpec => ({
  name,
  description: `tool ${name}`,
  inputSchema: { type: "object", properties: { n: { type: "number" } } },
  execute,
});

Deno.test("EhtMcpServer registers and lists tools with name/description/inputSchema", () => {
  const server = new EhtMcpServer();
  server.register(spec("eht_html"));
  server.register(spec("eht_question"));
  assertEquals(server.listTools(), [
    {
      name: "eht_html",
      description: "tool eht_html",
      inputSchema: { type: "object", properties: { n: { type: "number" } } },
    },
    {
      name: "eht_question",
      description: "tool eht_question",
      inputSchema: { type: "object", properties: { n: { type: "number" } } },
    },
  ]);
});

Deno.test("EhtMcpServer callTool invokes the registered execute and returns its result", async () => {
  const server = new EhtMcpServer();
  server.register(spec("eht_question", async (input) => ({ got: input })));
  assertEquals(await server.callTool("eht_question", { q: 1 }), {
    got: { q: 1 },
  });
});

Deno.test("EhtMcpServer callTool throws on an unknown tool name", async () => {
  const server = new EhtMcpServer();
  server.register(spec("eht_html"));
  await assertRejects(() => server.callTool("nope", {}));
});

Deno.test("EhtMcpServer serves one shared instance across registrations (ADR-0007)", () => {
  const server = new EhtMcpServer();
  server.register(spec("eht_html"));
  server.register(spec("eht_question"));
  server.register(spec("eht_question", async () => "replacement"));
  assertEquals(server.listTools().map((t) => t.name), [
    "eht_html",
    "eht_question",
  ]);
});

const sleep = (ms: number): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<void>();
  setTimeout(resolve, ms);
  return promise;
};

Deno.test("withProgressKeepalive pings onProgress while pending and stops after settle", async () => {
  let pings = 0;
  const base = spec("eht_question", async () => {
    await sleep(30);
    return "answer";
  });
  const wrapped = withProgressKeepalive(base, () => {
    pings++;
  }, 5);
  const result = await wrapped.execute({ question: "ok?" });
  assertEquals(result, "answer");
  assert(pings >= 2, `expected >=2 progress pings, got ${pings}`);
  const afterSettle = pings;
  await sleep(25);
  assertEquals(
    pings,
    afterSettle,
    "keepalive timer must stop once execute settles",
  );
});

Deno.test("withProgressKeepalive passes input through and keeps spec identity", async () => {
  const seen: unknown[] = [];
  const base = spec("eht_html", async (input) => {
    seen.push(input);
    return { ok: true };
  });
  const wrapped = withProgressKeepalive(base, () => {});
  assertEquals(wrapped.name, base.name);
  assertEquals(wrapped.description, base.description);
  assertEquals(wrapped.inputSchema, base.inputSchema);
  assertEquals(await wrapped.execute({ blocks: [] }), { ok: true });
  assertEquals(seen, [{ blocks: [] }]);
});

Deno.test("EhtMcpServer re-registration replaces the execute body", async () => {
  const server = new EhtMcpServer();
  server.register(spec("t", () => Promise.resolve("first")));
  server.register(spec("t", () => Promise.resolve("second")));
  assertEquals(await server.callTool("t", {}), "second");
});

Deno.test("withProgressKeepalive stops pinging after execute rejects", async () => {
  let pings = 0;
  const failing = spec("eht_question", () => Promise.reject(new Error("boom")));
  const wrapped = withProgressKeepalive(failing, () => pings++, 5);
  await assertRejects(() => wrapped.execute({}), Error, "boom");
  await new Promise((resolve) => setTimeout(resolve, 25));
  const settled = pings;
  await new Promise((resolve) => setTimeout(resolve, 25));
  assertEquals(pings, settled); // timer cleared on rejection too
});

Deno.test("EhtMcpServer notifyProgress fires the emitProgress hook", () => {
  const seen: string[] = [];
  const server = new EhtMcpServer({ emitProgress: (name) => seen.push(name) });
  server.notifyProgress("eht_question");
  assertEquals(seen, ["eht_question"]);
  // No hook: no-op, no throw.
  new EhtMcpServer().notifyProgress("x");
});

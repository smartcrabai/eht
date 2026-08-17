import { assert, assertEquals, assertThrows } from "@std/assert";
import type { Adapter, CapabilityFlags, ToolSpec } from "../types.ts";
import { selectSupplyStrategy, supplyTools } from "./supply.ts";

const caps = (over: Partial<CapabilityFlags> = {}): CapabilityFlags => ({
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: false,
  supportsPerToolDisable: false,
  supportsCustomToolApi: false,
  supportsPermissionCallback: false,
  nativeSessionStoreVerified: false,
  ...over,
});

const spec = (name: string): ToolSpec => ({
  name,
  description: `tool ${name}`,
  inputSchema: { type: "object" },
  execute: async () => name,
});

Deno.test("selectSupplyStrategy prefers native when the custom tool API is supported", () => {
  assertEquals(
    selectSupplyStrategy(caps({ supportsCustomToolApi: true })),
    "native",
  );
  assertEquals(
    selectSupplyStrategy(caps({ supportsCustomToolApi: false })),
    "mcp",
  );
});

Deno.test("supplyTools registers every spec via adapter.registerTool when native", () => {
  const registered: string[] = [];
  const adapter: Adapter = {
    provider: "claude",
    capabilities: caps({ supportsCustomToolApi: true }),
    registerTool: (s) => {
      registered.push(s.name);
    },
    resume: async () => {},
  };
  const mcpRegistered: string[] = [];
  const strategy = supplyTools([spec("a"), spec("b")], adapter, {
    register: (s) => mcpRegistered.push(s.name),
  });
  assertEquals(strategy, "native");
  assertEquals(registered, ["a", "b"]);
  assertEquals(
    mcpRegistered,
    [],
    "MCP server must never be used when native is chosen",
  );
});

Deno.test("supplyTools fails loud when the native flag is set but registerTool is missing", () => {
  const adapter: Adapter = {
    provider: "claude",
    capabilities: caps({ supportsCustomToolApi: true }),
    resume: async () => {},
  };
  assertThrows(() => supplyTools([spec("a")], adapter, { register: () => {} }));
});

Deno.test("supplyTools registers every spec via the shared MCP server otherwise", () => {
  const mcpRegistered: string[] = [];
  const adapter: Adapter = {
    provider: "cline",
    capabilities: caps({ supportsCustomToolApi: false }),
    // Present but must never be called: "never both".
    registerTool: () => {
      throw new Error("registerTool must not be called for MCP strategy");
    },
    resume: async () => {},
  };
  const strategy = supplyTools([spec("a"), spec("b")], adapter, {
    register: (s) => mcpRegistered.push(s.name),
  });
  assertEquals(strategy, "mcp");
  assertEquals(mcpRegistered, ["a", "b"]);
});

Deno.test("supplyTools registers nothing for an empty spec list", () => {
  const registered: string[] = [];
  const strategy = supplyTools([], {
    provider: "pi",
    capabilities: caps({ supportsCustomToolApi: true }),
    registerTool: (s) => {
      registered.push(s.name);
    },
    resume: async () => {},
  }, { register: () => registered.push("mcp!") });
  assertEquals(strategy, "native");
  assertEquals(registered, []);
});

Deno.test("supplyTools mcp branch wraps specs with progress keepalive", async () => {
  const registered: ToolSpec[] = [];
  const pings: string[] = [];
  const server = {
    register: (s: ToolSpec) => registered.push(s),
    notifyProgress: (name: string) => pings.push(name),
  };
  const adapter: Adapter = {
    provider: "cline",
    capabilities: caps({ supportsCustomToolApi: false }),
    resume: () => Promise.resolve(),
  };
  const { promise: gate, resolve: release } = Promise.withResolvers<string>();
  const question: ToolSpec = {
    name: "eht_question",
    description: "q",
    inputSchema: {},
    execute: () => gate,
  };
  supplyTools([question], adapter, server, 5);
  const pending = registered[0].execute({});
  await new Promise((r) => setTimeout(r, 25));
  release("answer");
  assertEquals(await pending, "answer");
  assert(pings.length >= 2, "progress pings fired while blocked");
  assert(pings.every((p) => p === "eht_question"));
  const settled = pings.length;
  await new Promise((r) => setTimeout(r, 20));
  assertEquals(pings.length, settled); // stopped after settle
});

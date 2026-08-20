// ADR-0007: stdio transport entry for the shared EHT MCP server. MCP-only
// Providers (Cline) spawn this as `deno run -A src/tools/mcp_stdio.ts` and
// speak newline-delimited JSON-RPC 2.0 on stdin/stdout. The three EHT tools
// forward to the main-process tool bridge (HTTP POST $EHT_TOOL_BRIDGE_URL);
// eht_question may block for minutes, so serveMcpStdio runs every call under
// a progress keepalive that echoes the client's _meta.progressToken.
// Importable for tests: all side effects live in main().
import type { ToolSpec } from "../types.ts";
import { createHtmlTool, createQuestionTool } from "./eht_tools.ts";
import { createEhtPlanTool } from "../plan_mode.ts";
import { EhtMcpServer, serveMcpStdio } from "./mcp_server.ts";

/** Tool-bridge coordinates handed to this process via env (ADR-0007). */
export interface ToolBridge {
  url: string;
  token: string;
}

/**
 * Forward one tool call to the main-process tool bridge. No explicit fetch
 * timeout: eht_question blocks until the user answers (ADR-0007). Resolves
 * with the bridge `result`; rejects with the bridge `error` on non-200 (the
 * error body is JSON when the bridge produced it, anything else falls back
 * to the HTTP status).
 */
export async function callBridge(
  bridge: ToolBridge,
  name: string,
  input: unknown,
): Promise<unknown> {
  const res = await fetch(bridge.url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: bridge.token, name, input }),
  });
  const text = await res.text();
  let body: { result?: unknown; error?: unknown } = {};
  try {
    body = JSON.parse(text);
  } catch {
    // Non-JSON error body (proxy page, crash dump) — the status says enough.
  }
  if (!res.ok) {
    throw new Error(
      typeof body.error === "string"
        ? body.error
        : `tool bridge HTTP ${res.status}`,
    );
  }
  return body.result;
}

/**
 * The html/plan factories take synchronous callbacks, but the bridge is
 * async. Each execute() builds a FRESH tool instance whose callback starts
 * the bridge call, so concurrent executions never share a slot (a shared
 * slot would cross-return each other's bridge result). Bridge errors
 * surface as tool errors and the MCP result carries the bridge's value.
 */
export function bridgeSynced<T>(
  createTool: (fire: (value: T) => void) => ToolSpec,
  invoke: (value: T, input: unknown) => Promise<unknown>,
): ToolSpec {
  const meta = createTool(() => {}); // name/description/inputSchema only
  return {
    name: meta.name,
    description: meta.description,
    inputSchema: meta.inputSchema,
    async execute(input: unknown): Promise<unknown> {
      let call: Promise<unknown> | undefined;
      const spec = createTool((value) => {
        call = invoke(value, input);
      });
      await spec.execute(input); // validates input, then fires the callback
      if (!call) {
        throw new Error(`${meta.name}: bridge call was not started`);
      }
      return await call;
    },
  };
}

/** The three EHT tools as bridge-forwarding ToolSpecs (ADR-0007). */
export function bridgeTools(bridge: ToolBridge): ToolSpec[] {
  return [
    bridgeSynced(
      createHtmlTool,
      (blocks) => callBridge(bridge, "eht_html", { blocks }),
    ),
    createQuestionTool((q) =>
      callBridge(bridge, "eht_question", q) as Promise<string>
    ),
    bridgeSynced(
      createEhtPlanTool,
      (_decision, input) => callBridge(bridge, "eht_plan", input),
    ),
  ];
}

async function main(): Promise<void> {
  // stdout is the protocol channel: every human-facing log goes to stderr.
  console.log = console.info = console.debug = (...data: unknown[]) =>
    console.error(...data);

  const fatal = (message: string): never => {
    console.error(`eht mcp stdio: ${message}`);
    Deno.exit(1);
  };
  const bridge: ToolBridge = {
    url: Deno.env.get("EHT_TOOL_BRIDGE_URL") ??
      fatal("EHT_TOOL_BRIDGE_URL must be set"),
    token: Deno.env.get("EHT_TOOL_BRIDGE_TOKEN") ??
      fatal("EHT_TOOL_BRIDGE_TOKEN must be set"),
  };

  const server = new EhtMcpServer();
  for (const spec of bridgeTools(bridge)) {
    server.register(spec);
  }

  const handle = serveMcpStdio(server, {
    stdin: Deno.stdin.readable,
    stdout: Deno.stdout.writable,
  });
  await handle.done; // serve until the Provider closes stdin
}

if (import.meta.main) {
  await main();
}

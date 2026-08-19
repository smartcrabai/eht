import type { ToolSpec } from "../types.ts";
import { NdjsonRpcPeer, type NdjsonRpcSink } from "../rpc.ts";

/**
 * Minimal in-process EHT MCP server. stdio-less for now: Adapter Hosts wrap
 * MCP-only Providers (e.g. Cline) around ONE shared instance of this server
 * (ADR-0007); the transport is wired up later by the Host.
 */
export class EhtMcpServer {
  #tools = new Map<string, ToolSpec>();
  /** ADR-0007: emits an MCP progress notification for a long-running call. */
  readonly emitProgress?: (toolName: string) => void;

  constructor(opts: { emitProgress?: (toolName: string) => void } = {}) {
    this.emitProgress = opts.emitProgress;
  }

  /** Fire a progress ping for `name` (no-op without an emitProgress hook). */
  notifyProgress(name: string): void {
    this.emitProgress?.(name);
  }

  /** Register a ToolSpec; re-registering the same name replaces it. */
  register(spec: ToolSpec): void {
    this.#tools.set(spec.name, spec);
  }

  /** MCP tools/list equivalent. */
  listTools(): { name: string; description: string; inputSchema: unknown }[] {
    return [...this.#tools.values()].map((spec) => ({
      name: spec.name,
      description: spec.description,
      inputSchema: spec.inputSchema,
    }));
  }

  /**
   * MCP tools/call equivalent; throws on unknown tool names. With
   * `opts.onProgress`, the call is wrapped in a keepalive that fires the
   * hook every `opts.keepaliveMs` (default 30s) while execute is pending —
   * serveMcpStdio uses this to echo the client's progressToken (ADR-0007).
   */
  async callTool(
    name: string,
    input: unknown,
    opts: { onProgress?: () => void; keepaliveMs?: number } = {},
  ): Promise<unknown> {
    const spec = this.#tools.get(name);
    if (!spec) {
      throw new Error(`Unknown tool: ${name}`);
    }
    if (!opts.onProgress) {
      return spec.execute(input);
    }
    return await withProgressKeepalive(spec, opts.onProgress, opts.keepaliveMs)
      .execute(input);
  }
}

/** ADR-0007: options for {@link serveMcpStdio}. */
export interface ServeMcpStdioOptions {
  /** Byte stream of incoming MCP frames (e.g. `Deno.stdin.readable`). */
  stdin: ReadableStream<Uint8Array>;
  /** Outgoing byte stream (e.g. `Deno.stdout.writable`). */
  stdout: WritableStream<Uint8Array>;
  /** Progress keepalive interval for calls carrying _meta.progressToken. */
  keepaliveMs?: number;
}

/** Handle returned by {@link serveMcpStdio}. */
export interface McpStdioHandle {
  /** The peer speaking JSON-RPC 2.0 to the MCP client. */
  peer: NdjsonRpcPeer;
  /** Resolves when stdin closes; rejects on a malformed incoming line. */
  done: Promise<void>;
}

/**
 * ADR-0007: serve the shared EHT MCP server over stdio. MCP on stdio is
 * newline-delimited JSON-RPC 2.0, so this reuses the NDJSON-RPC peer
 * (src/rpc.ts): requests are dispatched to MCP method handlers, unknown
 * methods get the peer's automatic -32601, and client notifications
 * (`notifications/initialized`, `notifications/cancelled`) are ignored per
 * JSON-RPC semantics. Request ids may be numbers or strings (JSON-RPC 2.0;
 * MCP SDKs in other languages use string ids).
 *
 * Methods:
 * - `initialize` → protocolVersion/capabilities/serverInfo handshake
 * - `ping` → `{}`
 * - `tools/list` → `{ tools: server.listTools() }`
 * - `tools/call` `{ name, arguments, _meta? }` → success wraps the result as
 *   `{ content: [{ type: "text", text: JSON.stringify(result) }] }`; a
 *   throwing tool becomes `{ isError: true, content: [...] }` (MCP tool
 *   errors are results, not protocol errors).
 *
 * Progress: when the client sends `_meta.progressToken`, the call runs under
 * a keepalive that emits `notifications/progress` echoing that token every
 * 30s while the tool is pending — this is what keeps a minutes-long
 * eht_question call alive (ADR-0007).
 */
export function serveMcpStdio(
  server: EhtMcpServer,
  opts: ServeMcpStdioOptions,
): McpStdioHandle {
  const encoder = new TextEncoder();
  const writer = opts.stdout.getWriter();
  // Writes queue in order on the locked writer; a failed write (EPIPE)
  // is logged, never thrown — the sink contract is synchronous.
  const sink: NdjsonRpcSink = {
    send: (line) => {
      writer.write(encoder.encode(line)).catch((err: unknown) => {
        console.error("eht mcp stdio: stdout write failed:", err);
      });
    },
  };
  const peer = new NdjsonRpcPeer(sink);

  peer.onRequest("initialize", () => ({
    protocolVersion: "2025-06-18",
    capabilities: { tools: {} },
    serverInfo: { name: "eht", version: "0.1.0" },
  }));
  peer.onRequest("ping", () => ({}));
  peer.onRequest("tools/list", () => ({ tools: server.listTools() }));
  peer.onRequest("tools/call", async (params) => {
    const p = (params ?? {}) as Record<string, unknown>; // params validated below
    const name = p.name;
    if (typeof name !== "string") {
      return {
        isError: true,
        content: [{
          type: "text",
          text: "tools/call: `name` must be a string",
        }],
      };
    }
    // MCP progress: the client supplies _meta.progressToken and matches
    // incoming notifications/progress on it. Without a token no keepalive
    // is sent — a notification with a fabricated token matches nothing.
    const meta = p._meta as Record<string, unknown> | undefined;
    const progressToken = typeof meta?.progressToken === "string" ||
        typeof meta?.progressToken === "number"
      ? meta.progressToken
      : undefined;
    try {
      const result = await server.callTool(name, p.arguments, {
        keepaliveMs: opts.keepaliveMs,
        onProgress: progressToken === undefined
          ? undefined
          : () =>
            peer.notify("notifications/progress", {
              progressToken,
              progress: Date.now(),
            }),
      });
      return {
        content: [{ type: "text", text: JSON.stringify(result) }],
      };
    } catch (err) {
      return {
        isError: true,
        content: [{
          type: "text",
          text: err instanceof Error ? err.message : String(err),
        }],
      };
    }
  });
  // `notifications/initialized` and other client notifications need no
  // handler: the peer ignores unregistered notifications by design.

  const done = peer.attach(opts.stdin.pipeThrough(new TextDecoderStream()));
  // Mark `done` as handled so an ignored handle never trips the unhandled-
  // rejection hook; callers awaiting `done` still observe the rejection.
  done.catch((err: unknown) => {
    console.error("eht mcp stdio: stdin loop failed:", err);
  });
  return { peer, done };
}

/**
 * Wrap a ToolSpec so onProgress fires every intervalMs (default 30s) while
 * execute is pending and stops as soon as it settles. Over MCP these pings
 * become progress notifications that extend the tool-call lifetime — the
 * question tool may block for minutes (ADR-0007).
 */
export function withProgressKeepalive(
  spec: ToolSpec,
  onProgress: () => void,
  intervalMs = 30_000,
): ToolSpec {
  return {
    name: spec.name,
    description: spec.description,
    inputSchema: spec.inputSchema,
    async execute(input: unknown): Promise<unknown> {
      const timer = setInterval(onProgress, intervalMs);
      try {
        return await spec.execute(input);
      } finally {
        clearInterval(timer);
      }
    },
  };
}

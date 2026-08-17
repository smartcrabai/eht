import type { ToolSpec } from "../types.ts";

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

  /** MCP tools/call equivalent; throws on unknown tool names. */
  async callTool(name: string, input: unknown): Promise<unknown> {
    const spec = this.#tools.get(name);
    if (!spec) {
      throw new Error(`Unknown tool: ${name}`);
    }
    return spec.execute(input);
  }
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

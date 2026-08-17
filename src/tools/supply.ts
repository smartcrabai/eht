import type { Adapter, CapabilityFlags, ToolSpec } from "../types.ts";
import { withProgressKeepalive } from "./mcp_server.ts";

/** How EHT tools are delivered to a Provider (ADR-0007). */
export type SupplyStrategy = "native" | "mcp";

/**
 * ADR-0007 hybrid: native custom-tool API when the Provider has one
 * (in-process, approval-skipped, low latency); otherwise the single shared
 * EHT MCP server. A single shared MCP server for every MCP-only Provider
 * was chosen over one MCP server per Provider because some Providers gate
 * MCP tools behind an approval step.
 */
export function selectSupplyStrategy(caps: CapabilityFlags): SupplyStrategy {
  return caps.supportsCustomToolApi ? "native" : "mcp";
}

/** The minimal EhtMcpServer surface supplyTools needs (single shared instance). */
export interface McpServerLike {
  register: (spec: ToolSpec) => void;
  /** Emits an MCP progress notification; keeps long tool calls alive (ADR-0007). */
  notifyProgress?: (toolName: string) => void;
}

/**
 * Register every spec through exactly one channel: the Adapter's native
 * registerTool when the strategy is native, else the shared MCP server.
 * Never both. When the Adapter declares supportsCustomToolApi but exposes
 * no registerTool, fail loud instead of silently falling back.
 */
export function supplyTools(
  specs: ToolSpec[],
  adapter: Adapter,
  mcpServer: McpServerLike,
  keepaliveMs = 30_000,
): SupplyStrategy {
  const strategy = selectSupplyStrategy(adapter.capabilities);
  if (strategy === "native") {
    if (typeof adapter.registerTool !== "function") {
      throw new Error(
        `Adapter ${adapter.provider} declares supportsCustomToolApi but exposes no ` +
          "registerTool; cannot supply tools natively (ADR-0007)",
      );
    }
    for (const spec of specs) adapter.registerTool(spec);
  } else {
    // MCP path: wrap every spec so a pending execute pings progress — the
    // question tool may block for minutes and Providers time out silent
    // tool calls (ADR-0007).
    for (const spec of specs) {
      mcpServer.register(
        withProgressKeepalive(
          spec,
          () => mcpServer.notifyProgress?.(spec.name),
          keepaliveMs,
        ),
      );
    }
  }
  return strategy;
}

/**
 * ADR-0006: Cursor Adapter Host entry. Spawned by the main process as
 * `deno run -A src/adapters/cursor.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. Typed against the real `@cursor/sdk` `.d.ts`
 * (ADR-0008 bundling; the SDK loads lazily at spawn so a missing bundle
 * fails with a descriptive error).
 *
 * Real SDK surface (verified against dist/esm/*.d.ts, v1.0.28):
 * - `Agent.create({ model, local: { cwd, customTools } }) → SDKAgent`
 *   (static factory; no client object — the guessed CursorClient did not
 *   exist)
 * - `agent.send(text) → Run`; `run.stream()` is an AsyncGenerator of
 *   SDKMessage; `run.wait()` settles the turn; `run.cancel()` interrupts
 * - `Agent.resume(agentId)` exists, but nativeSessionStoreVerified=false
 *   (ADR-0001), so EHT-level resume stays a descriptive throw until the
 *   on-disk store is verified on a real machine (実機検証).
 *
 * ADR-0001: the native session store is NOT verified for Cursor, so
 * resume() throws instead of guessing at the store format.
 *
 * Plan Mode is not offered (ADR-0004: the capability table declares neither
 * per-tool disable nor a permission callback). NOTE for 実機検証: the real
 * SDK HAS AgentOptions.tools/disallowedTools and a native create_plan tool,
 * so the cursor capability row should be revisited.
 */
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  type Chunk,
  drift,
  type HostContext,
  loadSdkOrThrow,
  nativeRefOrFallback,
  requireSession,
  runAdapterHost,
  unverifiedResumeError,
} from "./host_kit.ts";

// Type-only: erased at runtime; deno check resolves it from npm (ADR-0008).
import type * as CursorSdk from "@cursor/sdk";

const SDK_SPEC = "@cursor/sdk";

/** Lazy runtime load; literal-specifier import so the return value is typed. */
function loadSdk(): Promise<typeof CursorSdk> {
  // Literal specifier (== SDK_SPEC): deno types the module as typeof CursorSdk.
  return loadSdkOrThrow(SDK_SPEC, () => import("@cursor/sdk"));
}

/** CONTEXT.md Capability Flags for Cursor (adapter contract table). */
export const CURSOR_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: false,
  supportsPerToolDisable: false,
  supportsCustomToolApi: true,
  supportsPermissionCallback: false,
  nativeSessionStoreVerified: false, // ADR-0001: 実機検証が先
};

interface CursorSessionState {
  readonly agent: CursorSdk.SDKAgent;
  /** The in-flight Run while prompt() is streaming (interrupt target). */
  currentRun?: CursorSdk.Run;
}

/**
 * Cursor AdapterDriver. Constructed with the dynamically-imported SDK
 * namespace injected so tests can drive it with a structural fake (cast
 * once at the boundary).
 */
export class CursorDriver implements AdapterDriver {
  private readonly sessions = new Map<string, CursorSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: typeof CursorSdk,
  ) {}

  async createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: { command: string; env: Record<string, string> };
    },
  ): Promise<{ nativeRef: string }> {
    // supportsCustomToolApi=true: EHT tools register natively as
    // LocalAgentOptions.customTools (ADR-0007); opts.mcp is only for
    // MCP-only Providers and is ignored here.
    if (typeof this.sdk.Agent?.create !== "function") {
      throw drift("cursor", "Agent.create() export not found");
    }
    // The SDK only reveals agentId AFTER Agent.create, so the tool specs
    // resolve the session ref at CALL time via toolsForLateBound.
    let ref = "";
    const ehtTools = this.ctx.toolsForLateBound(() => ref);
    const agent = await this.sdk.Agent.create({
      local: {
        cwd: opts.workspacePath,
        customTools: this.toCustomTools(ehtTools),
      },
      ...(opts.model ? { model: { id: opts.model } } : {}),
    });
    ref = nativeRefOrFallback(agent.agentId);
    this.sessions.set(ref, { agent });
    return { nativeRef: ref };
  }

  resume(_session: Session): Promise<void> {
    // ADR-0001: nativeSessionStoreVerified=false — never guess at the native
    // store format; fail descriptively until the store is verified on a real
    // machine (実機検証). The SDK's Agent.resume(agentId) is the integration
    // point once verified.
    return Promise.reject(unverifiedResumeError("cursor"));
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    this.ctx.emitStatus(nativeRef, "running");
    const run = await state.agent.send(text);
    state.currentRun = run;
    try {
      for await (const message of run.stream()) {
        for (const chunk of this.chunksOf(message)) {
          this.ctx.emitStream({ sessionRef: nativeRef, ...chunk });
        }
      }
      const result = await run.wait();
      if (result.status === "error") {
        throw new Error(
          `cursor run failed: ${result.error?.message ?? "unknown error"}`,
        );
      }
      if (result.status === "cancelled") {
        throw new Error("cursor run was cancelled");
      }
      this.ctx.emitStatus(nativeRef, "idle");
    } catch (err) {
      this.ctx.emitStatus(nativeRef, "error");
      throw err;
    } finally {
      state.currentRun = undefined;
    }
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    const run = state.currentRun;
    if (!run) {
      throw new Error(
        `cursor: no active run to interrupt for session "${nativeRef}"`,
      );
    }
    await run.cancel();
  }

  async dispose(): Promise<void> {
    for (const state of this.sessions.values()) {
      try {
        state.agent.close();
      } catch {
        // Best-effort cleanup; the host process exits anyway.
      }
    }
    this.sessions.clear();
  }

  /**
   * ADR-0007: convert ToolSpecs into the SDK's custom-tool registration
   * form (LocalAgentOptions.customTools: Record<name, SDKCustomTool>).
   * The specs come from ctx.toolsForLateBound, so executions carry the
   * sessionRef that only exists after Agent.create returns.
   */
  private toCustomTools(
    specs: ToolSpec[],
  ): Record<string, CursorSdk.SDKCustomTool> {
    const tools: Record<string, CursorSdk.SDKCustomTool> = {};
    for (const spec of specs) {
      tools[spec.name] = {
        description: spec.description,
        inputSchema: spec.inputSchema as Record<string, CursorSdk.SDKJsonValue>,
        execute: (args) =>
          spec.execute(args).then((result) => ({
            // SDKCustomToolResult: text content blocks for the model.
            content: [{
              type: "text" as const,
              text: JSON.stringify(result ?? null),
            }],
          })),
      };
    }
    return tools;
  }

  /**
   * Classify one SDKMessage into stream chunks (CONTEXT.md Visibility
   * categories): assistant text → userOutput, tool_use blocks and tool_call
   * messages → toolCall, thinking → thought. Status/user/task/usage/system
   * messages carry no displayable output.
   */
  private chunksOf(message: CursorSdk.SDKMessage): Chunk[] {
    switch (message.type) {
      case "assistant": {
        const chunks: Chunk[] = [];
        for (const block of message.message.content) {
          if (block.type === "text") {
            chunks.push({ category: "userOutput", text: block.text });
          } else {
            // ToolUseBlock inside the assistant turn.
            chunks.push({
              category: "toolCall",
              text: `${block.name} ${JSON.stringify(block.input ?? "")}`,
            });
          }
        }
        return chunks;
      }
      case "tool_call": {
        const text =
          message.status === "completed" || message.status === "error"
            ? `${message.name} → ${
              typeof message.result === "string"
                ? message.result
                : JSON.stringify(message.result ?? "")
            }`
            : `${message.name} ${
              typeof message.args === "string"
                ? message.args
                : JSON.stringify(message.args ?? "")
            }`;
        return [{ category: "toolCall", text }];
      }
      case "thinking":
        return [{ category: "thought", text: message.text }];
      default:
        return [];
    }
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: "cursor",
    capabilities: CURSOR_CAPABILITIES,
    createDriver: (ctx) => new CursorDriver(ctx, sdk),
  });
}

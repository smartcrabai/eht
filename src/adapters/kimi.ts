/**
 * ADR-0006: Kimi Code Adapter Host entry. Spawned by the main process as
 * `deno run -A src/adapters/kimi.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. The Provider SDK is loaded lazily at spawn so a
 * missing bundle fails with a descriptive error (ADR-0008).
 */
import { applyPlanMode } from "../plan_mode.ts";
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  type Chunk,
  drift,
  type HostContext,
  loadSdkOrThrow,
  nativeRefOrFallback,
  nativeToolSpec,
  requireEhtPlanTool,
  requireSession,
  runAdapterHost,
} from "./host_kit.ts";

// Type-only: erased at runtime; deno check resolves it from npm (ADR-0008).
import type * as KimiSdk from "@moonshot-ai/kimi-agent-sdk";

const SDK_SPEC = "@moonshot-ai/kimi-agent-sdk";

/** Lazy runtime load; literal-specifier import so the return value is typed. */
function loadSdk(): Promise<typeof KimiSdk> {
  // Literal specifier (== SDK_SPEC): deno types the module as typeof KimiSdk.
  return loadSdkOrThrow(SDK_SPEC, () => import("@moonshot-ai/kimi-agent-sdk"));
}

/** CONTEXT.md Capability Flags for Kimi Code (adapter contract table). */
export const KIMI_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: true,
};

/**
 * Best-known built-in tool names of Kimi Code. applyPlanMode only matches on
 * names, so this list exists so Plan Mode can remove write-class tools from
 * the allowlist (ADR-0004). Kimi has no native plan-presentation tool
 * (NATIVE_PLAN_TOOL_NAMES.kimi = []).
 */
const KIMI_NATIVE_TOOL_NAMES: readonly string[] = [
  "Bash",
  "Edit",
  "Write",
  "Read",
  "Glob",
  "Grep",
  "WebFetch",
  "TodoWrite",
];

interface KimiSessionState {
  readonly session: KimiSdk.Session;
  /** The in-flight Turn while prompt() is streaming (interrupt target). */
  currentTurn?: KimiSdk.Turn;
}

/**
 * Kimi Code AdapterDriver. Constructed with the dynamically-imported SDK
 * object injected so tests can drive it with a fake SDK (cast once at the
 * boundary). The SDK entry point is the top-level createSession(); sessions
 * are synchronous handles whose prompt() returns a streaming Turn.
 */
export class KimiDriver implements AdapterDriver {
  private readonly sessions = new Map<string, KimiSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: typeof KimiSdk,
  ) {}

  createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: { command: string; env: Record<string, string> };
    },
  ): Promise<{ nativeRef: string }> {
    // supportsCustomToolApi=true: EHT tools register natively (ADR-0007);
    // opts.mcp is only for MCP-only Providers and is ignored here.
    // The native session id only exists after createSession returns, so the
    // tools bind the ref late (evaluated when a tool executes).
    let ref = "";
    const tools = this.ctx.toolsForLateBound(() => ref);
    const session = this.openSession({
      workDir: opts.workspacePath,
      ...(opts.model ? { model: opts.model } : {}),
    }, tools);
    ref = nativeRefOrFallback(session.sessionId);
    this.sessions.set(ref, { session });
    return Promise.resolve({ nativeRef: ref });
  }

  resume(session: Session): Promise<void> {
    // ADR-0001 passthrough: hand nativeRef to the Provider's native resume
    // (SessionOptions.sessionId); never parse or convert the native store.
    const ref = session.nativeRef;
    const native = this.openSession({
      workDir: session.workspace.path,
      sessionId: ref,
    }, this.ctx.toolsFor(ref));
    this.sessions.set(ref, { session: native });
    return Promise.resolve();
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    this.ctx.emitStatus(nativeRef, "running");
    const turn = state.session.prompt(text);
    state.currentTurn = turn;
    try {
      for await (const event of turn) {
        for (const chunk of this.chunksOf(event)) {
          this.ctx.emitStream({ sessionRef: nativeRef, ...chunk });
        }
      }
      // The turn settled when the event stream ended; surface a failed run.
      await turn.result;
      this.ctx.emitStatus(nativeRef, "idle");
    } catch (err) {
      this.ctx.emitStatus(nativeRef, "error");
      throw err;
    } finally {
      state.currentTurn = undefined;
    }
  }

  async setPlanMode(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const state = requireSession(this.sessions, nativeRef);
    const ehtPlanTool = requireEhtPlanTool(this.ctx.toolsFor(nativeRef));
    const result = applyPlanMode(
      this.currentTools(nativeRef),
      KIMI_CAPABILITIES,
      "kimi",
      active,
      ehtPlanTool,
    );
    // supportsPerToolDisable: re-register the allowlist natively (ADR-0004).
    // The SDK has no built-in-tool allowlist setter, so enforcement is
    // two-channel: the CLI's own plan mode gates the native write-class
    // tools, and the mutable session.externalTools list is re-registered
    // with exactly the EHT tools the allowlist keeps (eht_plan injected).
    const enforce = active && result.enforced;
    const allowedNames = new Set(result.tools.map((t) => t.name));
    state.session.externalTools = this.toExternalTools(
      this.ctx.toolsFor(nativeRef),
    ).filter((t) => !enforce || allowedNames.has(t.name));
    const applied = await state.session.setPlanMode(enforce);
    if (applied !== enforce) {
      throw drift(
        "kimi",
        `session.setPlanMode(${enforce}) did not take effect (got ${applied})`,
      );
    }
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    const turn = state.currentTurn;
    if (!turn) {
      throw new Error(
        `kimi: no active turn to interrupt for session "${nativeRef}"`,
      );
    }
    await turn.interrupt();
  }

  setModel(nativeRef: string, model: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    // Session.model is a mutable property; it applies from the next turn.
    state.session.model = model;
    return Promise.resolve();
  }

  async dispose(): Promise<void> {
    for (const state of this.sessions.values()) {
      try {
        await state.session.close();
      } catch {
        // Best-effort cleanup; the host process exits anyway.
      }
    }
    this.sessions.clear();
  }

  /** The SDK entry point: top-level createSession (sync session handle). */
  private openSession(
    options: { workDir: string; sessionId?: string; model?: string },
    tools: ToolSpec[],
  ): KimiSdk.Session {
    if (typeof this.sdk.createSession !== "function") {
      throw drift("kimi", "createSession() export not found");
    }
    return this.sdk.createSession({
      workDir: options.workDir,
      externalTools: this.toExternalTools(tools),
      ...(options.sessionId ? { sessionId: options.sessionId } : {}),
      ...(options.model ? { model: options.model } : {}),
    });
  }

  /**
   * ADR-0007: convert session-bound ToolSpecs (ctx.toolsFor /
   * ctx.toolsForLateBound) into the SDK's ExternalTool registration form
   * ({name, description, parameters, handler}). The wire wants a string
   * output; EHT tool results are JSON values.
   */
  private toExternalTools(tools: ToolSpec[]): KimiSdk.ExternalTool[] {
    return tools.map((spec) => ({
      name: spec.name,
      description: spec.description,
      parameters: spec.inputSchema,
      handler: (params: Record<string, unknown>) =>
        spec.execute(params).then((result) => ({
          output: JSON.stringify(result ?? null),
          message: "",
        })),
    }));
  }

  /** Native built-ins + EHT tools as ToolSpecs, for applyPlanMode (ADR-0004). */
  private currentTools(sessionRef: string): ToolSpec[] {
    return [
      ...KIMI_NATIVE_TOOL_NAMES.map(nativeToolSpec),
      ...this.ctx.toolsFor(sessionRef),
    ];
  }

  /**
   * Classify one SDK stream event into stream chunks (CONTEXT.md Visibility
   * categories): ToolCall/ToolResult → toolCall, thinking content → thought,
   * text content → userOutput. Wire requests (ApprovalRequest etc.) and
   * lifecycle events carry no displayable output.
   */
  private chunksOf(event: KimiSdk.StreamEvent): Chunk[] {
    switch (event.type) {
      case "ContentPart": {
        // The SDK's ContentPart is z.infer of a Zod-3-era discriminated
        // union, which collapses to unknown under the hoisted Zod 4 types —
        // narrow structurally (text/think are the displayable parts).
        const part = event.payload as {
          type: string;
          text?: unknown;
          think?: unknown;
        };
        if (part.type === "text" && typeof part.text === "string") {
          return [{ category: "userOutput", text: part.text }];
        }
        if (part.type === "think" && typeof part.think === "string") {
          return [{ category: "thought", text: part.think }];
        }
        return [];
      }
      case "ToolCall": {
        const call = event.payload;
        const args = call.function.arguments;
        return [{
          category: "toolCall",
          text: args ? `${call.function.name} ${args}` : call.function.name,
        }];
      }
      case "ToolResult": {
        const output = event.payload.output;
        return [{
          category: "toolCall",
          text: typeof output === "string"
            ? output
            : JSON.stringify(output ?? ""),
        }];
      }
      default:
        return [];
    }
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: "kimi",
    capabilities: KIMI_CAPABILITIES,
    createDriver: (ctx) => new KimiDriver(ctx, sdk),
  });
}

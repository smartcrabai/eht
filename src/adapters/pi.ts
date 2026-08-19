/**
 * ADR-0006: Pi Adapter Host entry. Spawned by the main process as
 * `deno run -A src/adapters/pi.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. Typed against the real
 * `@mariozechner/pi-coding-agent` `.d.ts` (v0.73.1); the SDK loads lazily
 * at spawn so a missing bundle fails with a descriptive error (ADR-0008).
 *
 * Real SDK surface (verified against dist/*.d.ts):
 * - `createAgentSession({ cwd, model?, customTools, tools? }) → { session }`
 * - `session.prompt(text)` settles when the turn ends; output arrives via
 *   `session.subscribe(listener)` as AgentSessionEvents
 * - `session.abort()` interrupts; `session.setModel(Model)` switches models
 *   (resolved through `session.modelRegistry.find/getAvailable`)
 * - `session.setActiveToolsByName(names)` is the native allowlist used for
 *   Plan Mode (ADR-0004)
 * - `session.sessionFile` is the Provider-native store reference (jsonl)
 *
 * ADR-0001: the native session store is NOT verified for Pi
 * (nativeSessionStoreVerified=false), so resume() throws descriptively.
 */
import { applyPlanMode } from "../plan_mode.ts";
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  type Chunk,
  drift,
  type HostContext,
  loadSdkOrThrow,
  nativeToolSpec,
  requireEhtPlanTool,
  runAdapterHost,
  unverifiedResumeError,
} from "./host_kit.ts";

// Type-only: erased at runtime; deno check resolves it from npm (ADR-0008).
import type * as PiSdk from "@mariozechner/pi-coding-agent";

const SDK_SPEC = "@mariozechner/pi-coding-agent";
const PROVIDER = "pi" as const;

/**
 * Lazy runtime load; the literal specifier in the import thunk keeps the
 * SDK in Deno's static module graph (`deno task bundle:sdks`, ADR-0008).
 */
function loadSdk(): Promise<typeof PiSdk> {
  // Literal specifier (== SDK_SPEC): deno types the module as typeof PiSdk.
  return loadSdkOrThrow(
    SDK_SPEC,
    () => import("@mariozechner/pi-coding-agent"),
  );
}

/** CONTEXT.md Capability Flags for Pi (adapter contract table). */
export const PI_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: false, // ADR-0001: 実機検証が先
};

/**
 * Pi's default built-in tools (createCodingTools). applyPlanMode matches on
 * names, so this list feeds the write-class heuristic (ADR-0004).
 */
const PI_NATIVE_TOOL_NAMES: readonly string[] = [
  "read",
  "bash",
  "edit",
  "write",
  "grep",
  "find",
  "ls",
];

interface PiSessionState {
  readonly session: PiSdk.AgentSession;
}

/**
 * Pi AdapterDriver. Constructed with the dynamically-imported SDK namespace
 * injected so tests can drive it with a structural fake (cast once at the
 * boundary).
 */
export class PiDriver implements AdapterDriver {
  private readonly sessions = new Map<string, PiSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: typeof PiSdk,
  ) {}

  async createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: { command: string; env: Record<string, string> };
    },
  ): Promise<{ nativeRef: string }> {
    // supportsCustomToolApi=true: EHT tools register natively as customTools
    // (ADR-0007); opts.mcp is only for MCP-only Providers and is ignored.
    if (typeof this.sdk.createAgentSession !== "function") {
      throw drift(PROVIDER, "createAgentSession() export not found");
    }
    let ref = "";
    const { session } = await this.sdk.createAgentSession({
      cwd: opts.workspacePath,
      customTools: this.toToolDefinitions(() => ref),
    });
    if (opts.model) await this.applyModel(session, opts.model);
    // ADR-0001: the native store reference is the jsonl session file; fall
    // back to the in-memory sessionId when the manager has not persisted.
    ref = session.sessionFile ?? session.sessionId;
    this.sessions.set(ref, { session });
    session.subscribe((event) => this.onEvent(ref, event));
    return { nativeRef: ref };
  }

  resume(_session: Session): Promise<void> {
    // ADR-0001: nativeSessionStoreVerified=false — never guess at the native
    // store format; fail descriptively until the store is verified on a real
    // machine (実機検証). createAgentSession({sessionManager}) +
    // sessionFile reload is the integration point once verified.
    return Promise.reject(unverifiedResumeError(PROVIDER));
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`pi: unknown session "${nativeRef}"`);
    this.ctx.emitStatus(nativeRef, "running");
    try {
      // Settles when the turn ends; output flows through the subscription.
      await state.session.prompt(text);
      this.ctx.emitStatus(nativeRef, "idle");
    } catch (err) {
      this.ctx.emitStatus(nativeRef, "error");
      throw err;
    }
  }

  async setPlanMode(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`pi: unknown session "${nativeRef}"`);
    const ehtPlanTool = requireEhtPlanTool(this.ctx.toolsFor(nativeRef));
    const result = applyPlanMode(
      this.currentTools(nativeRef),
      PI_CAPABILITIES,
      PROVIDER,
      active,
      ehtPlanTool,
    );
    // supportsPerToolDisable: re-register the allowlist natively (ADR-0004).
    if (active && result.enforced) {
      state.session.setActiveToolsByName(result.tools.map((t) => t.name));
    } else {
      // Plan Mode off: restore the default toolset (built-ins + EHT tools).
      state.session.setActiveToolsByName([
        ...PI_NATIVE_TOOL_NAMES,
        ...this.ctx.toolsFor(nativeRef).map((t) => t.name),
      ]);
    }
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`pi: unknown session "${nativeRef}"`);
    if (!state.session.isStreaming) {
      throw new Error(
        `pi: no active turn to interrupt for session "${nativeRef}"`,
      );
    }
    await state.session.abort();
  }

  async setModel(nativeRef: string, model: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`pi: unknown session "${nativeRef}"`);
    await this.applyModel(state.session, model);
  }

  async dispose(): Promise<void> {
    for (const state of this.sessions.values()) {
      try {
        state.session.dispose();
      } catch {
        // Best-effort cleanup; the host process exits anyway.
      }
    }
    this.sessions.clear();
  }

  /**
   * Resolve a model string ("provider/modelId" or a bare id matched against
   * the available models) and apply it to the session.
   */
  private async applyModel(
    session: PiSdk.AgentSession,
    model: string,
  ): Promise<void> {
    const registry = session.modelRegistry;
    const slash = model.indexOf("/");
    const found = slash >= 0
      ? registry.find(model.slice(0, slash), model.slice(slash + 1))
      : registry.getAvailable().find((m) => m.id === model);
    if (!found) {
      throw new Error(
        `pi: model "${model}" not found in the registry ` +
          `(use "provider/modelId" or an available model id)`,
      );
    }
    await session.setModel(found);
  }

  /**
   * ADR-0007: convert ToolSpecs into the SDK's ToolDefinition registration
   * form. Execute closures resolve the session-bound ToolSpec
   * (ctx.toolsFor) at CALL time so executions carry the sessionRef that only
   * exists after createAgentSession returns.
   */
  private toToolDefinitions(getRef: () => string): PiSdk.ToolDefinition[] {
    return this.ctx.ehtTools.map((spec) => ({
      name: spec.name,
      label: spec.name,
      description: spec.description,
      // ToolDefinition.parameters is a TypeBox TSchema; EHT ToolSpec carries
      // plain JSON Schema (structurally compatible input, cast once here —
      // runtime validation drift surfaces as a tool-call schema error).
      parameters: spec
        .inputSchema as unknown as PiSdk.ToolDefinition["parameters"],
      execute: (toolCallId, params) => {
        const bound = this.ctx.toolsFor(getRef()).find((t) =>
          t.name === spec.name
        );
        if (!bound) {
          return Promise.reject(
            new Error(`pi: eht tool not registered: ${spec.name}`),
          );
        }
        return bound.execute(params).then((result) => ({
          content: [{
            type: "text" as const,
            text: JSON.stringify(result ?? null),
          }],
          details: { toolCallId },
        }));
      },
    }));
  }

  /** Native built-ins + EHT tools as ToolSpecs, for applyPlanMode (ADR-0004). */
  private currentTools(sessionRef: string): ToolSpec[] {
    const natives = PI_NATIVE_TOOL_NAMES.map(nativeToolSpec);
    return [...natives, ...this.ctx.toolsFor(sessionRef)];
  }

  private onEvent(ref: string, event: PiSdk.AgentSessionEvent): void {
    for (const chunk of this.chunksOf(event)) {
      this.ctx.emitStream({ sessionRef: ref, ...chunk });
    }
  }

  /**
   * Classify one AgentSessionEvent into stream chunks (CONTEXT.md
   * Visibility categories): tool_execution_* → toolCall, assistant
   * thinking deltas → thought, text deltas → userOutput. Lifecycle events
   * (agent_start/end, turn_start/end, queue_update) carry no displayable
   * output.
   */
  private chunksOf(event: PiSdk.AgentSessionEvent): Chunk[] {
    switch (event.type) {
      case "tool_execution_start":
        return [{
          category: "toolCall",
          text: `${event.toolName} ${JSON.stringify(event.args ?? "")}`,
        }];
      case "tool_execution_end": {
        const result: unknown = event.result;
        return [{
          category: "toolCall",
          text: `${event.toolName} → ${
            typeof result === "string" ? result : JSON.stringify(result ?? "")
          }${event.isError ? " (error)" : ""}`,
        }];
      }
      case "message_update": {
        // AssistantMessageEvent: delta payloads are structurally narrowed —
        // the union's delta field is what carries displayable text.
        const delta = event.assistantMessageEvent as {
          type?: unknown;
          delta?: unknown;
        };
        if (typeof delta.delta !== "string" || delta.delta === "") return [];
        if (
          delta.type === "thinking_delta" || delta.type === "thinking_start"
        ) {
          return [{ category: "thought", text: delta.delta }];
        }
        return [{ category: "userOutput", text: delta.delta }];
      }
      default:
        return [];
    }
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: PROVIDER,
    capabilities: PI_CAPABILITIES,
    createDriver: (ctx) => new PiDriver(ctx, sdk),
  });
}

/**
 * ADR-0006: GitHub Copilot Adapter Host entry. Spawned by the main process
 * as `deno run -A src/adapters/copilot.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. The Provider SDK is loaded lazily at spawn so a
 * missing bundle fails with a descriptive error (ADR-0008; the bundled
 * Copilot CLI inside `@github/copilot-sdk` ships unmodified with its
 * LICENSE, per ADR-0008).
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
import type * as CopilotSdk from "@github/copilot-sdk";

const SDK_SPEC = "@github/copilot-sdk";

/** Lazy runtime load; literal-specifier import so the return value is typed. */
function loadSdk(): Promise<typeof CopilotSdk> {
  // Literal specifier (== SDK_SPEC): deno types the module as typeof CopilotSdk.
  return loadSdkOrThrow(SDK_SPEC, () => import("@github/copilot-sdk"));
}

/** CONTEXT.md Capability Flags for GitHub Copilot (adapter contract table). */
export const COPILOT_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: true,
};

/**
 * Best-known built-in tool names of the Copilot CLI. applyPlanMode only
 * matches on names, so this list exists so Plan Mode can remove write-class
 * tools from the allowlist (ADR-0004). Copilot has no native
 * plan-presentation tool (NATIVE_PLAN_TOOL_NAMES.copilot = []).
 */
const COPILOT_NATIVE_TOOL_NAMES: readonly string[] = [
  "bash",
  "edit",
  "create",
  "view",
  "glob",
  "grep",
  "web_fetch",
  "sql",
];

interface CopilotSessionState {
  readonly ref: string;
  session: CopilotSdk.CopilotSession;
}

/**
 * GitHub Copilot AdapterDriver. Constructed with the dynamically-imported
 * SDK object injected so tests can drive it with a fake SDK (cast once at
 * the boundary).
 */
export class CopilotDriver implements AdapterDriver {
  private client?: CopilotSdk.CopilotClient;
  private readonly sessions = new Map<string, CopilotSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: typeof CopilotSdk,
  ) {}

  async createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: { command: string; env: Record<string, string> };
    },
  ): Promise<{ nativeRef: string }> {
    // supportsCustomToolApi=true: EHT tools register natively (ADR-0007);
    // opts.mcp is only for MCP-only Providers and is ignored here.
    const client = await this.getClient();
    // The native session id only exists after createSession returns, so the
    // tools bind the ref late (evaluated when a tool executes).
    let ref = "";
    const tools = this.ctx.toolsForLateBound(() => ref);
    const session = await client.createSession({
      workingDirectory: opts.workspacePath,
      streaming: true,
      tools: this.toNativeTools(tools),
      ...(opts.model ? { model: opts.model } : {}),
    });
    ref = nativeRefOrFallback(session.sessionId);
    const state: CopilotSessionState = { ref, session };
    this.subscribe(state, session);
    this.sessions.set(ref, state);
    return { nativeRef: ref };
  }

  async resume(session: Session): Promise<void> {
    // ADR-0001 passthrough: hand nativeRef to the Provider's native resume;
    // never parse or convert the native store.
    const client = await this.getClient();
    const ref = session.nativeRef;
    const native = await client.resumeSession(ref, {
      tools: this.toNativeTools(this.ctx.toolsFor(ref)),
    });
    const state: CopilotSessionState = { ref, session: native };
    this.subscribe(state, native);
    this.sessions.set(ref, state);
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    this.ctx.emitStatus(nativeRef, "running");
    try {
      // sendAndWait resolves when the session goes idle (turn end).
      await state.session.sendAndWait({ prompt: text });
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
    const state = requireSession(this.sessions, nativeRef);
    const ehtPlanTool = requireEhtPlanTool(this.ctx.toolsFor(nativeRef));
    const result = applyPlanMode(
      this.currentTools(nativeRef),
      COPILOT_CAPABILITIES,
      "copilot",
      active,
      ehtPlanTool,
    );
    // supportsPerToolDisable: re-register the allowlist natively (ADR-0004).
    // The SDK takes availableTools at session create/resume, so the session
    // is re-resumed; resumeSession keeps the conversation (nativeRef IS the
    // Provider-native session id, ADR-0001).
    const client = await this.getClient();
    await state.session.disconnect();
    const session = await client.resumeSession(nativeRef, {
      tools: this.toNativeTools(this.ctx.toolsFor(nativeRef)),
      ...(active && result.enforced
        ? { availableTools: result.tools.map((t) => t.name) }
        : {}),
    });
    state.session = session;
    this.subscribe(state, session);
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    await state.session.abort();
  }

  async setModel(nativeRef: string, model: string): Promise<void> {
    const state = requireSession(this.sessions, nativeRef);
    await state.session.setModel(model);
  }

  async dispose(): Promise<void> {
    // Best-effort cleanup throughout; the host process exits anyway (and the
    // kit swallows dispose failures).
    for (const state of this.sessions.values()) {
      await state.session.disconnect().catch(() => {});
    }
    this.sessions.clear();
    await this.client?.stop().catch(() => {});
  }

  /** The SDK entry point: a CopilotClient wrapping the bundled Copilot CLI. */
  private async getClient(): Promise<CopilotSdk.CopilotClient> {
    if (this.client) return this.client;
    if (typeof this.sdk.CopilotClient !== "function") {
      throw drift("copilot", "CopilotClient export not found");
    }
    const client = new this.sdk.CopilotClient();
    await client.start();
    this.client = client;
    return client;
  }

  /**
   * ADR-0007: convert session-bound ToolSpecs (ctx.toolsFor /
   * ctx.toolsForLateBound) into the SDK's custom-tool registration form via
   * the defineTool helper.
   */
  private toNativeTools(tools: ToolSpec[]): CopilotSdk.Tool[] {
    if (typeof this.sdk.defineTool !== "function") {
      throw drift(
        "copilot",
        "defineTool export not found; cannot register EHT tools",
      );
    }
    return tools.map((spec) =>
      this.sdk.defineTool(spec.name, {
        description: spec.description,
        parameters: spec.inputSchema,
        handler: (input: unknown) => spec.execute(input),
      })
    );
  }

  /** Subscribe to the session event stream. */
  private subscribe(
    state: CopilotSessionState,
    session: CopilotSdk.CopilotSession,
  ): void {
    session.on((event) => this.onEvent(state, event));
  }

  private onEvent(
    state: CopilotSessionState,
    event: CopilotSdk.SessionEvent,
  ): void {
    for (const chunk of this.chunksOf(event)) {
      this.ctx.emitStream({ sessionRef: state.ref, ...chunk });
    }
  }

  /** Native built-ins + EHT tools as ToolSpecs, for applyPlanMode (ADR-0004). */
  private currentTools(sessionRef: string): ToolSpec[] {
    return [
      ...COPILOT_NATIVE_TOOL_NAMES.map(nativeToolSpec),
      ...this.ctx.toolsFor(sessionRef),
    ];
  }

  /**
   * Classify one SDK event into stream chunks (CONTEXT.md Visibility
   * categories): tool execution → toolCall, reasoning → thought, assistant
   * text → userOutput.
   */
  private chunksOf(event: CopilotSdk.SessionEvent): Chunk[] {
    switch (event.type) {
      case "assistant.message_delta":
        return [{ category: "userOutput", text: event.data.deltaContent }];
      case "assistant.message":
        return [{ category: "userOutput", text: event.data.content }];
      case "assistant.reasoning":
        return [{ category: "thought", text: event.data.content }];
      case "assistant.reasoning_delta":
        return [{ category: "thought", text: event.data.deltaContent }];
      case "tool.execution_start":
        return [{
          category: "toolCall",
          text: event.data.arguments !== undefined
            ? `${event.data.toolName} ${JSON.stringify(event.data.arguments)}`
            : event.data.toolName,
        }];
      case "tool.execution_complete": {
        const content = event.data.result?.content;
        return content ? [{ category: "toolCall", text: content }] : [];
      }
      default:
        return [];
    }
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: "copilot",
    capabilities: COPILOT_CAPABILITIES,
    createDriver: (ctx) => new CopilotDriver(ctx, sdk),
  });
}

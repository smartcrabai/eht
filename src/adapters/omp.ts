/**
 * ADR-0006: Adapter Host entry for Oh My Pi.
 *
 * Oh My Pi is a Bun-first package: its published entry points are TypeScript
 * and it requires the platform-native `pi_natives` addon. The main process
 * therefore starts this adapter with Bun (see src/app.ts). The adapter keeps
 * the SDK behind a lazy import so a missing bundled package fails at host
 * startup with an actionable error (ADR-0008).
 *
 * ADR-0007: EHT tools use Oh My Pi's native custom-tool API. The native
 * session store is not yet verified for resume (ADR-0001), so resume remains
 * an explicit error instead of guessing at the on-disk format.
 */
import { applyPlanMode } from "../plan_mode.ts";
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  formatValue,
  type HostContext,
  nativeToolSpec,
  requireEhtPlanTool,
  requireMember,
  runAdapterHost,
  type StreamEvent,
  unverifiedResumeError,
} from "./host_kit.ts";
import type * as OmpSdk from "@oh-my-pi/pi-coding-agent";

const SDK_SPEC = "@oh-my-pi/pi-coding-agent";
const PROVIDER = "omp" as const;

/** ADR-0006 Capability Flags for Oh My Pi. */
export const CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: false,
};

/** Runtime SDK seam. Tests inject a structural fake at this boundary. */
export interface OmpSdkModule {
  createAgentSession?: typeof OmpSdk.createAgentSession;
}

/** Provider-native session handle from the published SDK. */
export type OmpSessionHandle = OmpSdk.AgentSession;

/**
 * Duck-typed AgentSession surface the adapter depends on. Every member is
 * declared on the published SDK class; the structural view keeps SDK drift
 * fail-loud (requireMember) instead of surfacing as an opaque TypeError
 * against test-injected fakes.
 */
interface OmpSessionExtras {
  getActiveToolNames?: () => string[];
  subscribeRunState?: (
    listener: (state: "running" | "idle") => void,
  ) => () => void;
  setActiveToolsByName?: (names: string[]) => Promise<void> | void;
  abort?: (options?: unknown) => Promise<void> | void;
  getAvailableModels?: () => Array<{ id: string; provider?: string }>;
  setModel?: (model: unknown) => Promise<unknown> | unknown;
}

async function loadSdk(): Promise<OmpSdkModule> {
  try {
    return await import("@oh-my-pi/pi-coding-agent");
  } catch (err) {
    throw new Error(
      `Provider "${PROVIDER}" requires ${SDK_SPEC} and Bun with its native ` +
        `addon (run \`deno task bundle:sdks\`). Cause: ${err}`,
    );
  }
}

function activeToolNames(
  session: OmpSessionHandle & OmpSessionExtras,
): string[] {
  // The published AgentSession declares getActiveToolNames() ("names of
  // tools currently exposed at the top level"); there is no second shape.
  const getActiveToolNames = requireMember(
    session.getActiveToolNames,
    "AgentSession.getActiveToolNames()",
  );
  return [...getActiveToolNames.call(session)];
}

function snapshotSpecs(
  session: OmpSessionHandle & OmpSessionExtras,
  ehtTools: ToolSpec[],
): { specs: ToolSpec[]; names: string[] } {
  const byName = new Map<string, ToolSpec>();
  for (const spec of ehtTools) byName.set(spec.name, spec);
  const names = activeToolNames(session);
  for (const name of names) {
    if (!byName.has(name)) byName.set(name, nativeToolSpec(name));
  }
  for (const spec of ehtTools) {
    if (!names.includes(spec.name)) names.push(spec.name);
  }
  return { specs: [...byName.values()], names };
}

function toCustomTool(
  spec: ToolSpec,
): OmpSdk.CustomTool {
  return {
    name: spec.name,
    label: spec.name,
    description: spec.description,
    parameters: spec.inputSchema as OmpSdk.CustomTool["parameters"],
    loadMode: "essential",
    approval: "read",
    execute: async (_toolCallId, input) => {
      const result = await spec.execute(input);
      return {
        content: [{ type: "text", text: formatValue(result) }],
        details: result,
      };
    },
  };
}

interface SessionState {
  readonly session: OmpSessionHandle & OmpSessionExtras;
  readonly ehtTools: ToolSpec[];
  readonly baseSpecs: ToolSpec[];
  readonly baseNames: string[];
  readonly unsubscribe: () => void;
  readonly unsubscribeRunState?: () => void;
}

/** AdapterDriver using the published Oh My Pi AgentSession API. */
export class OmpDriver implements AdapterDriver {
  private readonly sessions = new Map<string, SessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: OmpSdkModule,
  ) {}

  async createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: {
        command: string;
        args?: string[];
        env: Record<string, string>;
      };
    },
  ): Promise<{ nativeRef: string }> {
    const createAgentSession = requireMember(
      this.sdk.createAgentSession,
      "createAgentSession()",
    );
    let nativeRef = "";
    const ehtTools = this.ctx.toolsForLateBound(() => nativeRef);
    const result = await createAgentSession({
      cwd: opts.workspacePath,
      ...(opts.model ? { modelPattern: opts.model } : {}),
      customTools: ehtTools.map(toCustomTool),
      hasUI: false,
    });
    const session = result.session as OmpSessionHandle & OmpSessionExtras;
    nativeRef = session.sessionFile ?? session.sessionId;
    const snapshot = snapshotSpecs(session, ehtTools);
    const unsubscribe = session.subscribe((event) => {
      this.onEvent(nativeRef, event);
    });
    const unsubscribeRunState = session.subscribeRunState?.((state) => {
      this.ctx.emitStatus(nativeRef, state);
    });
    this.sessions.set(nativeRef, {
      session,
      ehtTools,
      baseSpecs: snapshot.specs,
      baseNames: snapshot.names,
      unsubscribe,
      unsubscribeRunState,
    });
    return { nativeRef };
  }

  resume(_session: Session): Promise<void> {
    return Promise.reject(unverifiedResumeError(PROVIDER));
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = this.requireSession(nativeRef);
    if (state.unsubscribeRunState === undefined) {
      this.ctx.emitStatus(nativeRef, "running");
    }
    try {
      await state.session.prompt(text);
      if (state.unsubscribeRunState === undefined) {
        this.ctx.emitStatus(nativeRef, "idle");
      }
    } catch (err) {
      this.ctx.emitStatus(nativeRef, "error");
      throw err;
    }
  }

  async setPlanMode(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const state = this.requireSession(nativeRef);
    const ehtPlan = requireEhtPlanTool(state.ehtTools);
    const result = applyPlanMode(
      state.baseSpecs,
      CAPABILITIES,
      PROVIDER,
      active,
      ehtPlan,
    );
    const setActiveToolsByName = requireMember(
      state.session.setActiveToolsByName,
      "AgentSession.setActiveToolsByName()",
    );
    await setActiveToolsByName.call(
      state.session,
      active ? result.tools.map((tool) => tool.name) : state.baseNames,
    );
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) return;
    const abort = state.session.abort;
    if (typeof abort === "function") {
      await abort.call(state.session, { goalReason: "interrupted" });
    }
  }

  async setModel(nativeRef: string, model: string): Promise<void> {
    const state = this.requireSession(nativeRef);
    const getAvailableModels = requireMember(
      state.session.getAvailableModels,
      "AgentSession.getAvailableModels()",
    );
    const available = getAvailableModels.call(state.session);
    const selected = available.find((candidate) =>
      candidate.id === model ||
      `${candidate.provider ?? ""}/${candidate.id}` === model
    );
    if (!selected) {
      throw new Error(
        `Provider "${PROVIDER}" has no available model "${model}"`,
      );
    }
    const setModel = requireMember(
      state.session.setModel,
      "AgentSession.setModel()",
    );
    await setModel.call(state.session, selected);
  }

  async dispose(): Promise<void> {
    for (const state of this.sessions.values()) {
      state.unsubscribeRunState?.();
      state.unsubscribe();
      try {
        await state.session.dispose();
      } catch {
        // Best-effort cleanup; the host process exits after disposal.
      }
    }
    this.sessions.clear();
  }

  private onEvent(nativeRef: string, event: unknown): void {
    if (typeof event !== "object" || event === null) return;
    const value = event as Record<string, unknown>;
    const type = value.type;
    if (type === "tool_execution_start") {
      const toolName = typeof value.toolName === "string"
        ? value.toolName
        : "tool";
      this.ctx.emitStream({
        sessionRef: nativeRef,
        category: "toolCall",
        text: `${toolName} ${formatValue(value.args)}`.trim(),
      });
      if (toolName === "eht_question") {
        this.ctx.emitStatus(nativeRef, "waitingForInput");
      }
      return;
    }
    if (type === "tool_execution_end") {
      if (value.toolName === "eht_question") {
        this.ctx.emitStatus(nativeRef, "running");
      }
      return;
    }
    if (type === "content_start" || type === "content_end") {
      const contentType = value.contentType;
      const text = contentType === "reasoning" ? value.reasoning : value.text;
      if (typeof text !== "string" || text === "") return;
      const category: StreamEvent["category"] = contentType === "reasoning"
        ? "thought"
        : contentType === "tool"
        ? "toolCall"
        : "userOutput";
      this.ctx.emitStream({ sessionRef: nativeRef, category, text });
    }
  }

  private requireSession(nativeRef: string): SessionState {
    const state = this.sessions.get(nativeRef);
    if (!state) {
      throw new Error(`Provider "${PROVIDER}": unknown session "${nativeRef}"`);
    }
    return state;
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: PROVIDER,
    capabilities: CAPABILITIES,
    createDriver: (ctx) => new OmpDriver(ctx, sdk),
  });
}

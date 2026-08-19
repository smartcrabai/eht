/**
 * ADR-0006: Mastra Code Adapter Host entry. Spawned by the main process as
 * `deno run -A src/adapters/mastra.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. Typed against the real `@mastra/core` `.d.ts`
 * (v1.59.0); the SDK loads lazily at spawn so a missing bundle fails with a
 * descriptive error (ADR-0008).
 *
 * Real SDK surface (verified against dist/*.d.ts):
 * - `createCodingAgent({ id, name, model, instructions, tools, basePath })`
 *   from `@mastra/core/coding-agent` → `Agent`
 * - `agent.stream(messages, { abortSignal, activeTools })` →
 *   `MastraModelOutput`; `output.fullStream` is a ReadableStream of chunks
 *   (text-delta / reasoning-delta / tool-call / tool-result)
 * - `createTool` from `@mastra/core/tools` registers EHT tools (ADR-0007)
 * - Plan Mode (ADR-0004): the per-stream `activeTools` allowlist — no agent
 *   rebuild; the native `submit_plan` tool is filtered out of the allowlist
 *   and `eht_plan` is injected
 * - The Agent is stateless without a configured memory subsystem, so the
 *   driver accumulates conversation history itself (user/assistant text)
 *
 * ADR-0001: the native session store is NOT verified for Mastra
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
import type { Agent } from "@mastra/core/agent";
import type { MessageListInput } from "@mastra/core/agent/message-list";
import type * as MastraCodingAgent from "@mastra/core/coding-agent";
import type * as MastraTools from "@mastra/core/tools";

const SDK_SPEC = "@mastra/core";
const PROVIDER = "mastra" as const;

interface MastraSdkModules {
  codingAgent: typeof MastraCodingAgent;
  tools: typeof MastraTools;
}

/**
 * Lazy runtime load (two subpath imports). The literal specifiers in the
 * import thunk keep the SDK in Deno's static module graph
 * (`deno task bundle:sdks`, ADR-0008).
 */
async function loadSdk(): Promise<MastraSdkModules> {
  const [codingAgent, tools] = await loadSdkOrThrow(
    SDK_SPEC,
    () =>
      Promise.all([
        import("@mastra/core/coding-agent"),
        import("@mastra/core/tools"),
      ]),
  );
  return { codingAgent, tools };
}

/** CONTEXT.md Capability Flags for Mastra Code (adapter contract table). */
export const MASTRA_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: true, // submit_plan (ADR-0004: replaced by eht_plan)
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: false, // ADR-0001: 実機検証が先
};

/**
 * Best-known built-in tool names of Mastra Code. applyPlanMode matches on
 * names, so this list feeds the write-class heuristic (ADR-0004). The
 * native plan-presentation tool is submit_plan (plan_mode.ts
 * NATIVE_PLAN_TOOL_NAMES.mastra).
 */
const MASTRA_NATIVE_TOOL_NAMES: readonly string[] = [
  "submit_plan",
  "read_file",
  "write_file",
  "edit_file",
  "bash",
  "grep",
  "glob",
  "list_dir",
];

/** One accumulated conversation message (driver-side history). */
interface HistoryMessage {
  role: "user" | "assistant";
  content: string;
}

interface MastraSessionState {
  agent: Agent;
  readonly workspacePath: string;
  readonly history: HistoryMessage[];
  /** Plan Mode allowlist applied to every stream call while active. */
  planAllowlist: string[] | null;
  /** Aborts the in-flight stream (interrupt target). */
  controller: AbortController | null;
}

/**
 * Mastra Code AdapterDriver. Constructed with the dynamically-imported SDK
 * modules injected so tests can drive it with structural fakes (cast once
 * at the boundary).
 */
export class MastraDriver implements AdapterDriver {
  private readonly sessions = new Map<string, MastraSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: MastraSdkModules,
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
    const ref = crypto.randomUUID();
    const agent = this.buildAgent(opts.workspacePath, opts.model, () => ref);
    this.sessions.set(ref, {
      agent,
      workspacePath: opts.workspacePath,
      history: [],
      planAllowlist: null,
      controller: null,
    });
    return { nativeRef: ref };
  }

  resume(_session: Session): Promise<void> {
    // ADR-0001: nativeSessionStoreVerified=false — never guess at the native
    // store format; fail descriptively until the store is verified on a real
    // machine (実機検証). Mastra memory threads are the integration point
    // once verified.
    return Promise.reject(unverifiedResumeError(PROVIDER));
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`mastra: unknown session "${nativeRef}"`);
    this.ctx.emitStatus(nativeRef, "running");
    const controller = new AbortController();
    state.controller = controller;
    // Captured so the error path removes THIS turn's message: overlapping
    // prompts make an unconditional history.pop() drop the wrong turn.
    const userMessage: HistoryMessage = { role: "user", content: text };
    state.history.push(userMessage);
    try {
      // MessageListInput accepts ModelMessage[]; the driver's history is a
      // structural subset (role/content text pairs), cast once here. The
      // options literal feeds overload resolution directly (Parameters<>
      // would collapse to the last, options-less overload).
      const output = await state.agent.stream(
        state.history as unknown as MessageListInput,
        {
          abortSignal: controller.signal,
          ...(state.planAllowlist ? { activeTools: state.planAllowlist } : {}),
        },
      );
      for await (const chunk of output.fullStream) {
        for (const c of this.chunksOf(chunk)) {
          this.ctx.emitStream({ sessionRef: nativeRef, ...c });
        }
      }
      const error = await output.error;
      if (error) throw error;
      const assistantText = await output.text;
      if (assistantText) {
        state.history.push({ role: "assistant", content: assistantText });
      }
      this.ctx.emitStatus(nativeRef, "idle");
    } catch (err) {
      // Drop this turn's user message (by reference — see push site).
      const index = state.history.indexOf(userMessage);
      if (index >= 0) state.history.splice(index, 1);
      this.ctx.emitStatus(nativeRef, "error");
      throw err;
    } finally {
      state.controller = null;
    }
  }

  async setPlanMode(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`mastra: unknown session "${nativeRef}"`);
    const ehtPlanTool = requireEhtPlanTool(this.ctx.toolsFor(nativeRef));
    const result = applyPlanMode(
      this.currentTools(nativeRef),
      MASTRA_CAPABILITIES,
      PROVIDER,
      active,
      ehtPlanTool,
    );
    // supportsPerToolDisable: the per-stream activeTools allowlist enforces
    // it natively (ADR-0004) — submit_plan and write-class tools drop out,
    // eht_plan stays.
    state.planAllowlist = active && result.enforced
      ? result.tools.map((t) => t.name)
      : null;
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`mastra: unknown session "${nativeRef}"`);
    if (!state.controller) {
      return Promise.reject(
        new Error(
          `mastra: no active turn to interrupt for session "${nativeRef}"`,
        ),
      );
    }
    state.controller.abort();
  }

  async setModel(nativeRef: string, model: string): Promise<void> {
    const state = this.sessions.get(nativeRef);
    if (!state) throw new Error(`mastra: unknown session "${nativeRef}"`);
    // Agents bind the model at construction; rebuild (stateless — history
    // lives in the driver, so the conversation survives).
    state.agent = this.buildAgent(state.workspacePath, model, () => nativeRef);
  }

  async dispose(): Promise<void> {
    this.sessions.clear();
  }

  /** The SDK entry point: createCodingAgent with the EHT tools registered. */
  private buildAgent(
    workspacePath: string,
    model: string | undefined,
    getRef: () => string,
  ): Agent {
    if (typeof this.sdk.codingAgent.createCodingAgent !== "function") {
      throw drift(PROVIDER, "createCodingAgent() export not found");
    }
    return this.sdk.codingAgent.createCodingAgent({
      id: "eht-mastra",
      name: "EHT Mastra Code",
      model: model ?? "",
      instructions: "You are a coding agent driven by EHT.",
      basePath: workspacePath,
      tools: this.toMastraTools(getRef),
    });
  }

  /**
   * ADR-0007: convert ToolSpecs into Mastra tools via createTool. Execute
   * closures resolve the session-bound ToolSpec (ctx.toolsFor) at CALL time
   * so executions carry the sessionRef that only exists after createSession
   * returns. Mastra's SchemaLike accepts JSON-Schema-shaped objects (via
   * schema-compat); our inputSchema passes structurally, cast once here.
   */
  private toMastraTools(
    getRef: () => string,
  ): Record<string, ReturnType<typeof MastraTools.createTool>> {
    if (typeof this.sdk.tools.createTool !== "function") {
      throw drift(PROVIDER, "createTool() export not found");
    }
    const tools: Record<string, ReturnType<typeof MastraTools.createTool>> = {};
    for (const spec of this.ctx.ehtTools) {
      tools[spec.name] = this.sdk.tools.createTool(
        {
          id: spec.name,
          description: spec.description,
          inputSchema: spec.inputSchema as Parameters<
            typeof MastraTools.createTool
          >[0]["inputSchema"],
          execute: (input: unknown) => {
            const bound = this.ctx.toolsFor(getRef()).find((t) =>
              t.name === spec.name
            );
            if (!bound) {
              return Promise.reject(
                new Error(`mastra: eht tool not registered: ${spec.name}`),
              );
            }
            return bound.execute(input);
          },
        } as Parameters<typeof MastraTools.createTool>[0],
      );
    }
    return tools;
  }

  /** Native built-ins + EHT tools as ToolSpecs, for applyPlanMode (ADR-0004). */
  private currentTools(sessionRef: string): ToolSpec[] {
    const natives = MASTRA_NATIVE_TOOL_NAMES.map(nativeToolSpec);
    return [...natives, ...this.ctx.toolsFor(sessionRef)];
  }

  /**
   * Classify one stream chunk into stream chunks (CONTEXT.md Visibility
   * categories): tool-call/tool-result → toolCall, reasoning-delta →
   * thought, text-delta → userOutput. Lifecycle/finish chunks carry no
   * displayable output.
   */
  private chunksOf(chunk: { type: string; payload?: unknown }): Chunk[] {
    const payload = chunk.payload as Record<string, unknown> | undefined;
    switch (chunk.type) {
      case "text-delta":
        return typeof payload?.text === "string"
          ? [{ category: "userOutput", text: payload.text }]
          : [];
      case "reasoning-delta":
        return typeof payload?.text === "string"
          ? [{ category: "thought", text: payload.text }]
          : [];
      case "tool-call":
        return [{
          category: "toolCall",
          text: `${String(payload?.toolName ?? "?")} ${
            JSON.stringify(payload?.args ?? "")
          }`,
        }];
      case "tool-result":
        return [{
          category: "toolCall",
          text: `${String(payload?.toolName ?? "?")} → ${
            typeof payload?.result === "string"
              ? payload.result
              : JSON.stringify(payload?.result ?? "")
          }${payload?.isError === true ? " (error)" : ""}`,
        }];
      default:
        return [];
    }
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  await runAdapterHost({
    provider: PROVIDER,
    capabilities: MASTRA_CAPABILITIES,
    createDriver: (ctx) => new MastraDriver(ctx, sdk),
  });
}

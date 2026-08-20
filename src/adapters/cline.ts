/**
 * ADR-0006: Adapter Host entry for Cline Core.
 *
 * Cline exposes an embeddable `ClineCore` SDK, not the old CLI-shaped
 * `createSession` surface. EHT uses Cline's MCP settings loader to install
 * the shared EHT MCP server temporarily, then drives sessions through
 * `ClineCore.start/send/abort`.
 *
 * ADR-0007: Cline remains MCP-only. EHT tools are never registered through
 * `extraTools`; the shared stdio MCP server is the single tool path.
 * ADR-0004: Cline's runtime approval callback mechanically denies write-class
 * tools while Plan Mode is active.
 * ADR-0001: the Cline native store is not verified for resume yet.
 */
import { applyPlanMode, EHT_PLAN_TOOL_NAME } from "../plan_mode.ts";
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  drift,
  EHT_MCP_SERVER_NAME,
  formatValue,
  type HostContext,
  loadSdkOrThrow,
  nativeToolSpec,
  requireMember,
  runAdapterHost,
  type StreamEvent,
  unverifiedResumeError,
} from "./host_kit.ts";
import type * as ClineSdk from "@cline/sdk";

const SDK_SPEC = "@cline/sdk";
const PROVIDER = "cline" as const;

/** ADR-0006 Capability Flags for Cline. */
export const CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: false,
  supportsMidSessionModelSwitch: false,
  supportsPerToolDisable: false,
  supportsCustomToolApi: false,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: false,
};

/** Runtime SDK seam. Tests inject a structural fake at this boundary. */
export interface ClineSdkModule {
  ClineCore?: typeof ClineSdk.ClineCore;
  ALL_DEFAULT_TOOL_NAMES?: readonly string[];
  resolveDefaultMcpSettingsPath?: typeof ClineSdk.resolveDefaultMcpSettingsPath;
  loadMcpSettingsFile?: typeof ClineSdk.loadMcpSettingsFile;
  updateMcpSettingsFile?: typeof ClineSdk.updateMcpSettingsFile;
}

type McpOptions = {
  command: string;
  args?: string[];
  env: Record<string, string>;
};

function loadSdk(): Promise<ClineSdkModule> {
  return loadSdkOrThrow(SDK_SPEC, () => import("@cline/sdk"));
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseModel(
  model: string | undefined,
  env: Record<string, string>,
): { providerId: string; modelId: string; apiKey?: string } {
  const configuredProvider = env.CLINE_PROVIDER_ID ?? "anthropic";
  const configuredModel = env.CLINE_MODEL_ID ?? "claude-sonnet-4-5";
  const selected = model ?? configuredModel;
  const slash = selected.indexOf("/");
  const providerId = slash > 0 ? selected.slice(0, slash) : configuredProvider;
  const modelId = slash > 0 ? selected.slice(slash + 1) : selected;
  const apiKey = env[`${providerId.toUpperCase()}_API_KEY`];
  return { providerId, modelId, ...(apiKey ? { apiKey } : {}) };
}

function statusOf(
  value: unknown,
): "running" | "waitingForInput" | "idle" | "error" | null {
  if (typeof value !== "string") return null;
  switch (value) {
    case "running":
    case "pending":
      return "running";
    case "waiting":
    case "waitingForInput":
      return "waitingForInput";
    case "failed":
    case "error":
      return "error";
    case "idle":
    case "completed":
    case "cancelled":
      return "idle";
    default:
      return null;
  }
}

interface SessionState {
  readonly nativeRef: string;
  readonly ehtTools: ToolSpec[];
  readonly baseSpecs: ToolSpec[];
  readonly denied: Set<string>;
}

/** AdapterDriver using the published ClineCore SDK surface. */
export class ClineDriver implements AdapterDriver {
  private readonly sessions = new Map<string, SessionState>();
  private core: ClineSdk.ClineCore | null = null;
  private unsubscribeCore: (() => void) | undefined;
  private mcpPath: string | undefined;
  private previousMcp: unknown;
  private hadPreviousMcp = false;
  private installedMcp: unknown;
  /**
   * Serializes install/restore of the shared MCP settings entry.
   * installMcpServer is check-then-act across awaits: two concurrent
   * createSession calls could both see "not installed" and the second would
   * record the first's just-installed eht entry as previousMcp, so
   * restoreMcpServer would resurrect a stale "eht" server in the user's
   * global Cline settings. It also serializes process-wide core creation.
   * The chain itself never rejects.
   */
  private mcpChain: Promise<void> = Promise.resolve();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: ClineSdkModule,
  ) {}

  async createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: McpOptions;
    },
  ): Promise<{ nativeRef: string }> {
    if (!opts.mcp) {
      throw new Error(
        `Provider "${PROVIDER}": createSession requires opts.mcp — ` +
          "Cline has no native custom-tool API (ADR-0007).",
      );
    }
    const mcp = opts.mcp;
    await this.enqueueMcp(() => this.installMcpServer(mcp));
    try {
      // Serialize core creation with MCP settings updates: ClineCore is
      // process-wide, so concurrent sessions must share one instance.
      const core = await this.enqueueMcp(() => this.ensureCore());
      const model = parseModel(opts.model, this.ctx.env);
      const result = await core.start({
        config: {
          cwd: opts.workspacePath,
          providerId: model.providerId,
          modelId: model.modelId,
          ...(model.apiKey ? { apiKey: model.apiKey } : {}),
          systemPrompt: "",
          enableTools: true,
          enableSpawnAgent: false,
          enableAgentTeams: false,
          disableMcpSettingsTools: false,
        },
        source: "eht",
        mode: "user",
        interactive: false,
      });
      const nativeRef = result.sessionId;
      const ehtTools = this.ctx.toolsFor(nativeRef);
      const nativeNames = this.nativeToolNames();
      const byName = new Map<string, ToolSpec>();
      for (const name of nativeNames) byName.set(name, nativeToolSpec(name));
      for (const tool of ehtTools) byName.set(tool.name, tool);
      this.sessions.set(nativeRef, {
        nativeRef,
        ehtTools,
        baseSpecs: [...byName.values()],
        denied: new Set(),
      });
      return { nativeRef };
    } catch (err) {
      if (this.sessions.size === 0) {
        await this.enqueueMcp(() => this.restoreMcpServer());
      }
      throw err;
    }
  }

  resume(_session: Session): Promise<void> {
    return Promise.reject(unverifiedResumeError(PROVIDER));
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const state = this.requireSession(nativeRef);
    const core = requireMember(this.core ?? undefined, "ClineCore");
    this.ctx.emitStatus(nativeRef, "running");
    try {
      await core.send({ sessionId: state.nativeRef, prompt: text });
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
    const state = this.requireSession(nativeRef);
    const ehtPlan = state.ehtTools.find((tool) =>
      tool.name === EHT_PLAN_TOOL_NAME
    );
    if (!ehtPlan) {
      throw drift(PROVIDER, "HostContext.toolsFor() is missing eht_plan");
    }
    state.denied.clear();
    const result = applyPlanMode(
      state.baseSpecs,
      CAPABILITIES,
      PROVIDER,
      active,
      ehtPlan,
      (name) => state.denied.add(name),
    );
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const core = this.core;
    if (!core || !this.sessions.has(nativeRef)) return;
    await core.abort(nativeRef);
  }

  async dispose(): Promise<void> {
    this.unsubscribeCore?.();
    this.unsubscribeCore = undefined;
    try {
      await this.core?.dispose();
    } catch {
      // Best-effort cleanup; the host process exits after disposal.
    }
    this.core = null;
    this.sessions.clear();
    await this.enqueueMcp(() => this.restoreMcpServer());
  }

  private nativeToolNames(): string[] {
    const names = requireMember(
      this.sdk.ALL_DEFAULT_TOOL_NAMES,
      "ALL_DEFAULT_TOOL_NAMES",
    );
    return [...new Set(names)];
  }

  private async ensureCore(): Promise<ClineSdk.ClineCore> {
    if (this.core) return this.core;
    const ClineCore = requireMember(this.sdk.ClineCore, "ClineCore");
    const toolPolicies = Object.fromEntries(
      this.nativeToolNames().map((name) => [
        name,
        { enabled: true, autoApprove: false },
      ]),
    );
    const core = await ClineCore.create({
      clientName: "eht",
      backendMode: "local",
      toolPolicies,
      capabilities: {
        requestToolApproval: (request) => {
          const state = this.sessions.get(request.sessionId);
          return {
            approved: state === undefined ||
              !state.denied.has(request.toolName),
          };
        },
      },
    });
    this.core = core;
    this.unsubscribeCore = core.subscribe((event) => this.onEvent(event));
    return core;
  }

  /** Run fn after the previous settings update settles (see mcpChain). */
  private enqueueMcp<T>(fn: () => Promise<T>): Promise<T> {
    const run = this.mcpChain.then(fn);
    this.mcpChain = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  }

  private async installMcpServer(opts: McpOptions): Promise<void> {
    const entry = {
      transport: {
        type: "stdio" as const,
        command: opts.command,
        ...(opts.args ? { args: opts.args } : {}),
        env: opts.env,
      },
    };
    if (this.mcpPath) {
      if (JSON.stringify(this.installedMcp) !== JSON.stringify(entry)) {
        throw new Error(
          `Provider "${PROVIDER}": one EHT MCP server configuration is ` +
            "shared by all Cline sessions in this host",
        );
      }
      return;
    }
    const resolvePath = requireMember(
      this.sdk.resolveDefaultMcpSettingsPath,
      "resolveDefaultMcpSettingsPath()",
    );
    const loadSettings = requireMember(
      this.sdk.loadMcpSettingsFile,
      "loadMcpSettingsFile()",
    );
    const updateSettings = requireMember(
      this.sdk.updateMcpSettingsFile,
      "updateMcpSettingsFile()",
    );
    const filePath = resolvePath();
    let settings: { mcpServers?: unknown };
    try {
      settings = loadSettings({ filePath });
    } catch (err) {
      if (!(err instanceof Deno.errors.NotFound)) throw err;
      settings = {};
    }
    const servers = isRecord(settings.mcpServers) ? settings.mcpServers : {};
    this.hadPreviousMcp = Object.hasOwn(servers, EHT_MCP_SERVER_NAME);
    this.previousMcp = structuredClone(servers[EHT_MCP_SERVER_NAME]);
    await updateSettings(filePath, (current) => {
      const currentServers = isRecord(current.mcpServers)
        ? current.mcpServers
        : {};
      return {
        ...current,
        mcpServers: { ...currentServers, [EHT_MCP_SERVER_NAME]: entry },
      };
    });
    this.mcpPath = filePath;
    this.installedMcp = entry;
  }

  private async restoreMcpServer(): Promise<void> {
    if (!this.mcpPath) return;
    const updateSettings = this.sdk.updateMcpSettingsFile;
    if (typeof updateSettings !== "function") return;
    const filePath = this.mcpPath;
    const previous = this.previousMcp;
    const hadPrevious = this.hadPreviousMcp;
    try {
      await updateSettings(filePath, (current) => {
        const servers = isRecord(current.mcpServers)
          ? { ...current.mcpServers }
          : {};
        if (hadPrevious) servers[EHT_MCP_SERVER_NAME] = previous;
        else delete servers[EHT_MCP_SERVER_NAME];
        return { ...current, mcpServers: servers };
      });
    } finally {
      this.mcpPath = undefined;
      this.previousMcp = undefined;
      this.hadPreviousMcp = false;
      this.installedMcp = undefined;
    }
  }

  private onEvent(event: unknown): void {
    if (!isRecord(event)) return;
    const payload = isRecord(event.payload) ? event.payload : event;
    const sessionId = typeof payload.sessionId === "string"
      ? payload.sessionId
      : undefined;
    if (!sessionId || !this.sessions.has(sessionId)) return;
    const type = event.type;
    if (type === "chunk") {
      const text = typeof payload.chunk === "string" ? payload.chunk : "";
      if (text) {
        this.ctx.emitStream({
          sessionRef: sessionId,
          category: "userOutput",
          text,
        });
      }
      return;
    }
    if (type === "pending_prompts") {
      this.ctx.emitStatus(
        sessionId,
        Array.isArray(payload.prompts) && payload.prompts.length > 0
          ? "waitingForInput"
          : "running",
      );
      return;
    }
    if (type === "pending_prompt_submitted") {
      this.ctx.emitStatus(sessionId, "running");
      return;
    }
    if (type === "ended") {
      const reason = String(payload.reason ?? "");
      this.ctx.emitStatus(
        sessionId,
        /error|fail/i.test(reason) ? "error" : "idle",
      );
      return;
    }
    if (type === "status") {
      const status = statusOf(payload.status);
      if (status) this.ctx.emitStatus(sessionId, status);
      return;
    }
    if (type === "agent_event") {
      this.onAgentEvent(sessionId, payload.event);
    }
  }

  private onAgentEvent(sessionRef: string, event: unknown): void {
    if (!isRecord(event)) return;
    const type = event.type;
    if (type === "agent_start" || type === "turn_start") {
      this.ctx.emitStatus(sessionRef, "running");
      return;
    }
    if (type === "agent_end" || type === "done") {
      this.ctx.emitStatus(sessionRef, "idle");
      return;
    }
    if (type === "error") {
      this.ctx.emitStatus(sessionRef, "error");
      return;
    }
    if (
      type !== "content_start" && type !== "content_update" &&
      type !== "content_end"
    ) return;
    const contentType = event.contentType;
    const toolName = typeof event.toolName === "string"
      ? event.toolName
      : undefined;
    if (contentType === "tool" && toolName === "eht_question") {
      this.ctx.emitStatus(
        sessionRef,
        type === "content_end" ? "running" : "waitingForInput",
      );
    }
    const text = contentType === "reasoning"
      ? event.reasoning
      : contentType === "tool"
      ? `${toolName ?? "tool"} ${
        formatValue(event.input ?? event.update ?? event.output)
      }`.trim()
      : event.text;
    if (typeof text !== "string" || text === "") return;
    const category: StreamEvent["category"] = contentType === "reasoning"
      ? "thought"
      : contentType === "tool"
      ? "toolCall"
      : "userOutput";
    this.ctx.emitStream({ sessionRef, category, text });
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
    createDriver: (ctx) => new ClineDriver(ctx, sdk),
  });
}

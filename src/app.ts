/**
 * EHT main-process orchestrator — the wiring the ADRs assume but nothing
 * owned until now. One instance per app run:
 *
 * - ADR-0006: owns one AdapterHost per Provider (lazy), routes its
 *   "stream"/"status" notifications to the UiServer stream, serves its
 *   "tool.execute" requests against the UI, and marks its running Sessions
 *   Error when the child crashes (crash isolation keeps the app alive).
 * - ADR-0001/0002: Session creation/resume goes through SessionStore with a
 *   remote Adapter shim (capabilities fetched once per host), so the native
 *   passthrough and provider-binding rules stay single-sourced.
 * - ADR-0004: setPlanMode round-trips to the Adapter Host and echoes the
 *   outcome to the UI ("plan.mode").
 * - ADR-0007: createSession hands MCP-only Providers the shared MCP server
 *   command plus tool-bridge coordinates (UiServer POST /tool).
 *
 * Vocabulary follows CONTEXT.md.
 */
import { AdapterHost, AdapterHostError } from "./adapter_host.ts";
import { fromFileUrl } from "@std/path";
import { createEhtPlanTool } from "./plan_mode.ts";
import type { SessionStore, WorkspaceStore } from "./session.ts";
import { createHtmlTool, createQuestionTool } from "./tools/eht_tools.ts";
import type {
  Adapter,
  CapabilityFlags,
  ProviderId,
  Session,
  SessionStatus,
} from "./types.ts";
import { PROVIDER_IDS, SESSION_STATUSES } from "./types.ts";

/** The slice of UiServer EhtApp uses; structural for tests. */
export interface StreamSink {
  broadcast(event: string, payload: unknown): void;
}

/** Where an Adapter Host entry module lives (ADR-0006). */
export type AdapterRuntime = "deno" | "node" | "bun";
export interface AdapterModuleSpec {
  module: string;
  runtime?: AdapterRuntime;
}

/** SDKs whose published runtime contract requires a non-Deno child. */
const DEFAULT_ADAPTER_RUNTIMES: Partial<
  Record<ProviderId, AdapterRuntime>
> = {
  omp: "bun",
};

/** Tool-bridge coordinates handed to MCP-only Providers (ADR-0007). */
export interface ToolBridgeInfo {
  url: string;
  token: string;
}

export interface EhtAppOptions {
  sessions: SessionStore;
  workspaces: WorkspaceStore;
  stream: StreamSink;
  /** Lazy: UiServer starts after the app exists; called per createSession. */
  bridge: () => ToolBridgeInfo | null;
  /** Absolute path of src/tools/mcp_stdio.ts (shared MCP server entry). */
  mcpServerModule: string;
  /** Overrides for adapter entry modules; default src/adapters/<id>.ts. */
  adapterModules?: Partial<Record<ProviderId, AdapterModuleSpec>>;
  /** Test seam: intercept AdapterHost construction. */
  hostFactory?: (provider: ProviderId, spec: AdapterModuleSpec) => AdapterHost;
}

/** One pending eht_question awaiting the user's answer via the UI. */
interface PendingQuestion {
  sessionRef: string | undefined;
  question: string;
  options?: string[];
  resolve: (answer: string) => void;
  reject: (err: Error) => void;
}

export class EhtApp {
  readonly #sessions: SessionStore;
  readonly #workspaces: WorkspaceStore;
  readonly #stream: StreamSink;
  readonly #bridge: () => ToolBridgeInfo | null;
  readonly #mcpServerModule: string;
  readonly #moduleOverrides: Partial<Record<ProviderId, AdapterModuleSpec>>;
  readonly #hostFactory?: (
    provider: ProviderId,
    spec: AdapterModuleSpec,
  ) => AdapterHost;
  readonly #hosts = new Map<ProviderId, AdapterHost>();
  /** In-flight #startHost per Provider — concurrent createSession shares it. */
  readonly #starting = new Map<ProviderId, Promise<AdapterHost>>();
  readonly #capabilities = new Map<ProviderId, CapabilityFlags>();
  readonly #pendingQuestions = new Map<string, PendingQuestion>();

  constructor(options: EhtAppOptions) {
    this.#sessions = options.sessions;
    this.#workspaces = options.workspaces;
    this.#stream = options.stream;
    this.#bridge = options.bridge;
    this.#mcpServerModule = options.mcpServerModule;
    this.#moduleOverrides = options.adapterModules ?? {};
    this.#hostFactory = options.hostFactory;
  }

  /** Provider picker data: capabilities are known once a host has started. */
  listProviders(): {
    id: ProviderId;
    capabilities: CapabilityFlags | null;
    available: boolean;
  }[] {
    return PROVIDER_IDS.map((id) => ({
      id,
      capabilities: this.#capabilities.get(id) ?? null,
      available: this.#moduleSpec(id) !== null,
    }));
  }

  listWorkspaces(): string[] {
    return this.#sessions.list().map((s) => s.workspace.path)
      .filter((path, i, all) => all.indexOf(path) === i);
  }

  openWorkspace(path: string): { ok: true; path: string } {
    const workspace = this.#workspaces.open(path);
    this.#sessions.load(workspace); // rehydrate the sidebar (ADR-0001 index)
    this.#broadcastSessions();
    return { ok: true, path: workspace.path };
  }

  listSessions(): Session[] {
    return this.#sessions.list();
  }

  /** Create a Session bound for life to `provider` (ADR-0002). */
  async createSession(
    provider: ProviderId,
    workspacePath: string,
  ): Promise<Session & { capabilities: CapabilityFlags }> {
    const host = await this.#ensureHost(provider);
    const workspace = this.#workspaces.open(workspacePath);
    const bridge = this.#bridge();
    const { nativeRef } = await host.call<{ nativeRef: string }>(
      "createSession",
      {
        workspacePath: workspace.path,
        // ADR-0007: MCP-only Providers get the shared server executable,
        // args, and bridge env; native-tool Providers ignore this entirely.
        mcp: bridge
          ? {
            command: "deno",
            args: ["run", "-A", this.#mcpServerModule],
            env: {
              EHT_TOOL_BRIDGE_URL: bridge.url,
              EHT_TOOL_BRIDGE_TOKEN: bridge.token,
            },
          }
          : undefined,
      },
    );
    const session = this.#sessions.create(provider, workspace, nativeRef);
    this.#broadcastSessions();
    return { ...session, capabilities: this.#capabilities.get(provider)! };
  }

  /**
   * ADR-0001 passthrough: SessionStore validates the provider binding
   * (ADR-0002) and store verification, then the host resumes natively.
   */
  async resumeSession(sessionId: string): Promise<{ ok: true }> {
    const session = this.#requireSession(sessionId);
    const host = await this.#ensureHost(session.provider);
    const remoteAdapter: Adapter = {
      provider: session.provider,
      capabilities: this.#capabilities.get(session.provider)!,
      resume: async (s) => {
        await host.call("resume", { session: s });
      },
    };
    await this.#sessions.resume(sessionId, remoteAdapter);
    this.#broadcastSessions();
    return { ok: true };
  }

  /**
   * Fire-and-forget: the turn streams back over "stream"/"status" events.
   * A rejected call (dead host, SDK failure) marks the Session Error.
   */
  sendPrompt(sessionId: string, text: string): { ok: true } {
    const session = this.#requireSession(sessionId);
    const host = this.#runningHost(session.provider);
    host.call("prompt", { sessionRef: session.nativeRef, text }).catch(() => {
      this.#setStatus(sessionId, "error");
    });
    return { ok: true };
  }

  async interrupt(sessionId: string): Promise<{ ok: true }> {
    const session = this.#requireSession(sessionId);
    await this.#runningHost(session.provider).call("interrupt", {
      sessionRef: session.nativeRef,
    });
    return { ok: true };
  }

  /** ADR-0004: toggle Plan Mode; the adapter reports whether it is enforced. */
  async setPlanMode(
    sessionId: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const session = this.#requireSession(sessionId);
    const result = await this.#runningHost(session.provider).call<{
      enforced: boolean;
      deniedTools: string[];
    }>("setPlanMode", { sessionRef: session.nativeRef, active });
    this.#stream.broadcast("plan.mode", {
      sessionRef: session.nativeRef,
      active,
      enforced: result.enforced,
    });
    return result;
  }

  async setModel(sessionId: string, model: string): Promise<{ ok: true }> {
    const session = this.#requireSession(sessionId);
    await this.#runningHost(session.provider).call("setModel", {
      sessionRef: session.nativeRef,
      model,
    });
    return { ok: true };
  }

  /** UI answer to a pending eht_question (CONTEXT.md WaitingForInput). */
  answerQuestion(requestId: string, answer: string): { ok: true } {
    const pending = this.#pendingQuestions.get(requestId);
    if (!pending) throw new Error(`Unknown question: ${requestId}`);
    this.#pendingQuestions.delete(requestId);
    // #askUi marked the session WaitingForInput; the answer means the turn
    // is running again — most adapters emit no status until the turn ends.
    if (pending.sessionRef) {
      const session = this.#byNativeRef(pending.sessionRef);
      if (session?.status === "waitingForInput") {
        this.#setStatus(session.id, "running");
      }
    }
    pending.resolve(answer);
    return { ok: true };
  }

  /**
   * Serve one Adapter Host "tool.execute" request (and the identical HTTP
   * tool bridge used by the shared MCP server, ADR-0007). Validation is
   * single-sourced here via the real tool factories.
   */
  async executeTool(call: {
    name: string;
    input: unknown;
    sessionRef?: string;
  }): Promise<unknown> {
    // ADR-0007: the shared MCP stdio server cannot know which session the
    // Provider is running, so bridge calls arrive unattributed. Attribute
    // them to the sole active session when unambiguous; without this the UI
    // keys the tool output under "undefined" and never renders it.
    const sessionRef = typeof call.sessionRef === "string" &&
        call.sessionRef !== ""
      ? call.sessionRef
      : this.#soleActiveSessionRef();
    switch (call.name) {
      case "eht_html": {
        const tool = createHtmlTool((blocks) =>
          this.#stream.broadcast("tool.html", { sessionRef, blocks })
        );
        return await tool.execute(call.input);
      }
      case "eht_question": {
        const tool = createQuestionTool((q) => this.#askUi(sessionRef, q));
        return await tool.execute(call.input);
      }
      case "eht_plan": {
        const tool = createEhtPlanTool(() => {});
        const result = await tool.execute(call.input) as {
          choice: number;
          label: string;
        };
        const input = call.input as Record<string, unknown>; // validated above
        this.#stream.broadcast("tool.plan", {
          sessionRef,
          title: input.title,
          html: input.html,
          options: input.options,
          choice: result.choice,
          label: result.label,
        });
        return result;
      }
      default:
        throw new Error(`Unknown EHT tool: ${call.name}`);
    }
  }

  /**
   * The webview (re)connected to the stream. A browser reload loses every
   * event the UI keeps only client-side — re-broadcast pending eht_question
   * modals so a refresh cannot strand a question the model is blocked on.
   */
  streamReconnected(): void {
    this.#broadcastSessions();
    for (const [requestId, pending] of this.#pendingQuestions) {
      this.#stream.broadcast("tool.question", {
        requestId,
        sessionRef: pending.sessionRef,
        question: pending.question,
        options: pending.options,
      });
    }
  }

  /** Stop every Adapter Host and fail pending questions. */
  async shutdown(): Promise<void> {
    for (const pending of this.#pendingQuestions.values()) {
      pending.reject(new AdapterHostError("app shutting down"));
    }
    this.#pendingQuestions.clear();
    // Hosts still starting are not in #hosts yet — wait for them so their
    // child processes are stopped too instead of orphaned.
    await Promise.all(
      [...this.#starting.values()].map((p) => p.catch(() => {})),
    );
    await Promise.all(
      [...this.#hosts.values()].map((host) => host.stop().catch(() => {})),
    );
    this.#hosts.clear();
  }

  /** Start (or return) the Adapter Host for a Provider; caches capabilities. */
  async #ensureHost(provider: ProviderId): Promise<AdapterHost> {
    const running = this.#hosts.get(provider);
    if (running) return running;
    // Check-then-act across awaits: cache the in-flight start BEFORE the
    // first await so concurrent createSession calls share one child process.
    const starting = this.#starting.get(provider);
    if (starting) return starting;
    const promise = this.#startHost(provider);
    this.#starting.set(provider, promise);
    try {
      return await promise;
    } finally {
      this.#starting.delete(provider);
    }
  }

  async #startHost(provider: ProviderId): Promise<AdapterHost> {
    const spec = this.#moduleSpec(provider);
    if (!spec) {
      throw new Error(`No adapter module for provider "${provider}"`);
    }
    const host = this.#hostFactory?.(provider, spec) ??
      new AdapterHost({
        provider,
        adapterModule: spec.module,
        runtime: spec.runtime,
      });
    host.onRequest(
      "tool.execute",
      (params) =>
        this.executeTool(
          params as {
            name: string;
            input: unknown;
            sessionRef?: string;
          },
        ),
    );
    host.onEvent(
      "stream",
      (params) => this.#stream.broadcast("stream", params),
    );
    host.onEvent("status", (params) => this.#onStatusEvent(params));
    host.onCrash(() => this.#onHostCrash(provider));
    await host.start();
    try {
      this.#capabilities.set(
        provider,
        await host.call<CapabilityFlags>("capabilities"),
      );
    } catch (err) {
      // A host that cannot answer "capabilities" is unusable; do not orphan
      // the child process (shutdown() only stops hosts in #hosts).
      await host.stop().catch(() => {});
      throw err;
    }
    this.#hosts.set(provider, host);
    return host;
  }

  #runningHost(provider: ProviderId): AdapterHost {
    const host = this.#hosts.get(provider);
    if (!host) {
      throw new AdapterHostError(
        `No running adapter host for provider "${provider}"`,
      );
    }
    return host;
  }

  #moduleSpec(provider: ProviderId): AdapterModuleSpec | null {
    const override = this.#moduleOverrides[provider];
    const spec = override ??
      {
        // fromFileUrl, not .pathname: URL.pathname keeps percent-encoding,
        // so installs under paths with spaces would fail the stat probe.
        module: fromFileUrl(
          new URL(`./adapters/${provider}.ts`, import.meta.url),
        ),
        runtime: DEFAULT_ADAPTER_RUNTIMES[provider],
      };
    try {
      Deno.statSync(spec.module);
      return spec;
    } catch {
      return null; // adapter not implemented / not bundled → unavailable
    }
  }

  #onStatusEvent(params: unknown): void {
    const p = params as { sessionRef?: unknown; status?: unknown };
    if (typeof p.sessionRef !== "string") return;
    if (!(SESSION_STATUSES as readonly string[]).includes(String(p.status))) {
      return;
    }
    const session = this.#byNativeRef(p.sessionRef);
    if (!session) return;
    this.#setStatus(session.id, p.status as SessionStatus);
  }

  /** Crash isolation (ADR-0006): mark this Provider's active Sessions Error. */
  #onHostCrash(provider: ProviderId): void {
    this.#hosts.delete(provider);
    for (const session of this.#sessions.list()) {
      if (
        session.provider === provider &&
        (session.status === "running" || session.status === "waitingForInput")
      ) {
        this.#setStatus(session.id, "error");
      }
    }
    for (const [requestId, pending] of this.#pendingQuestions) {
      const session = pending.sessionRef === undefined
        ? undefined
        : this.#byNativeRef(pending.sessionRef);
      if (session?.provider === provider) {
        this.#pendingQuestions.delete(requestId);
        pending.reject(new AdapterHostError("adapter host crashed"));
      }
    }
    this.#broadcastSessions();
  }

  #askUi(
    sessionRef: string | undefined,
    q: { question: string; options?: string[] },
  ): Promise<string> {
    const requestId = crypto.randomUUID();
    if (sessionRef) {
      const session = this.#byNativeRef(sessionRef);
      if (session) this.#setStatus(session.id, "waitingForInput");
    }
    const { promise, resolve, reject } = Promise.withResolvers<string>();
    this.#pendingQuestions.set(requestId, {
      sessionRef,
      question: q.question,
      options: q.options,
      resolve,
      reject,
    });
    this.#stream.broadcast("tool.question", {
      requestId,
      sessionRef,
      question: q.question,
      options: q.options,
    });
    return promise;
  }

  #setStatus(sessionId: string, status: SessionStatus): void {
    try {
      this.#sessions.setStatus(sessionId, status);
    } catch {
      return; // unknown session — stale event from a dead host generation
    }
    this.#broadcastSessions();
  }

  #byNativeRef(nativeRef: string): Session | undefined {
    return this.#sessions.list().find((s) => s.nativeRef === nativeRef);
  }

  /**
   * The nativeRef of the only session currently mid-turn, or undefined when
   * zero or several sessions are active (attribution would be a guess).
   */
  // ponytail: shared MCP calls are ambiguous with >1 active Session; add per-session bridge routing when the Provider exposes a session id.
  #soleActiveSessionRef(): string | undefined {
    const active = this.#sessions.list().filter(
      (s) => s.status === "running" || s.status === "waitingForInput",
    );
    return active.length === 1 ? active[0].nativeRef : undefined;
  }

  #requireSession(sessionId: string): Session {
    const session = this.#sessions.get(sessionId);
    if (!session) throw new Error(`Unknown session: ${sessionId}`);
    return session;
  }

  #broadcastSessions(): void {
    this.#stream.broadcast("sessions", { sessions: this.#sessions.list() });
  }
}

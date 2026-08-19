/**
 * ADR-0006: child-side kit for Adapter Host entries. Each Provider adapter
 * module calls {@link runAdapterHost} with an {@link AdapterDef}; the kit
 * owns the NDJSON-RPC stdio channel (src/rpc.ts) and maps the main-process
 * method surface onto the adapter's {@link AdapterDriver}.
 *
 * Main → child requests served here:
 *   capabilities                          → CapabilityFlags
 *   createSession {workspacePath, model?} → { nativeRef }
 *   resume       {session}                → { ok: true }   (ADR-0001 passthrough)
 *   prompt       {sessionRef, text}       → { ok: true }   (streams via notifications)
 *   setPlanMode  {sessionRef, active}     → { enforced, deniedTools } (ADR-0004)
 *   interrupt    {sessionRef}             → { ok: true }
 *   setModel     {sessionRef, model}      → { ok: true }
 *
 * Child → main notifications: "started" {provider}, "stream" {sessionRef,
 * category, text}, "status" {sessionRef, status}.
 * Child → main requests: "tool.execute" {name, input} — the EHT tools
 * (eht_html / eht_question / eht_plan) execute in the MAIN process against
 * the UI; ctx.ehtTools are forwarding ToolSpecs the driver registers with
 * the Provider natively (ADR-0007).
 *
 * stdout stays NDJSON-clean: console.log/info/debug are redirected to
 * stderr because a Provider SDK writing to stdout would be a protocol
 * error on the main side (adapter_host.ts pumpStdout).
 */
import { NdjsonRpcPeer } from "../rpc.ts";
import { createEhtPlanTool, EHT_PLAN_TOOL_NAME } from "../plan_mode.ts";
import { createHtmlTool, createQuestionTool } from "../tools/eht_tools.ts";
import type {
  CapabilityFlags,
  ProviderId,
  Session,
  SessionStatus,
  ToolSpec,
} from "../types.ts";

/** One chunk of Provider output routed to the UI stream (CONTEXT.md categories). */
export interface StreamEvent {
  /** Provider-native session reference (Session.nativeRef). */
  sessionRef: string;
  category: "toolCall" | "userOutput" | "thought";
  text: string;
}

/** Services the kit hands to the driver at construction. */
export interface HostContext {
  /**
   * EHT tools (eht_html / eht_question / eht_plan) as forwarding ToolSpecs:
   * execute round-trips to the main process (validation and UI rendering
   * live there). Register natively via the Provider's custom-tool API, or
   * ignore when the Provider is MCP-only (the shared MCP server path,
   * ADR-0007). Sessionless: prefer {@link HostContext.toolsFor} so the main
   * process can attribute tool executions to a session.
   */
  readonly ehtTools: ToolSpec[];
  /**
   * The EHT tools bound to one session: execute forwards
   * {name, input, sessionRef} so the main process renders into the right
   * session view. Drivers register THESE per created/resumed session.
   */
  toolsFor(sessionRef: string): ToolSpec[];
  /**
   * Late-bound variant for SDKs that only reveal their native session id after
   * custom tools are registered (Oh My Pi). The getter is evaluated when the
   * tool executes, not when it is registered.
   */
  toolsForLateBound: (getSessionRef: () => string) => ToolSpec[];
  /** Push one output chunk to the UI stream. */
  emitStream(event: StreamEvent): void;
  /** Push a Session Status change (CONTEXT.md) for the sidebar. */
  emitStatus(sessionRef: string, status: SessionStatus): void;
  /** Adapter Host process environment (auth resolution, SDK config). */
  readonly env: Record<string, string>;
}

/** Provider-specific behavior an adapter implements; the kit does the rest. */
export interface AdapterDriver {
  /**
   * Start a new native session in the workspace; return its native ref.
   * `mcp` is present only for MCP-only Providers (ADR-0007): the shared
   * EHT MCP server command + args and the tool-bridge env the Provider must
   * receive when spawning it.
   */
  createSession(
    opts: {
      workspacePath: string;
      model?: string;
      mcp?: {
        command: string;
        args?: string[];
        env: Record<string, string>;
      };
    },
  ): Promise<{ nativeRef: string }>;
  /** ADR-0001: resume the session natively from the Provider's own store. */
  resume(session: Session): Promise<void>;
  /**
   * Send one user prompt. Long-running: stream output via ctx.emitStream
   * and settle when the Provider finishes the turn.
   */
  prompt(nativeRef: string, text: string): Promise<void>;
  /**
   * ADR-0004: toggle Plan Mode. Drivers on Providers with per-tool disable
   * re-register the tool allowlist (applyPlanMode computes it); others deny
   * mechanically via the permission callback. Absent → Plan Mode is not
   * offered on this Provider.
   */
  setPlanMode?(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }>;
  /** Cancel the in-flight turn, if the Provider supports interruption. */
  interrupt?(nativeRef: string): Promise<void>;
  /** Mid-session model switch (CapabilityFlags.supportsMidSessionModelSwitch). */
  setModel?(nativeRef: string, model: string): Promise<void>;
  /** Release SDK resources before the host exits (notification "die"). */
  dispose?(): Promise<void>;
}

/** Static adapter identity + capability declaration + driver factory. */
export interface AdapterDef {
  readonly provider: ProviderId;
  readonly capabilities: CapabilityFlags;
  createDriver(ctx: HostContext): AdapterDriver | Promise<AdapterDriver>;
}

function requireString(value: unknown, field: string): string {
  if (typeof value !== "string" || value === "") {
    throw new TypeError(`${field} must be a non-empty string`);
  }
  return value;
}

/** One output chunk without the routing ref (StreamEvent minus sessionRef). */
export type Chunk = Pick<StreamEvent, "category" | "text">;

/** Server name every adapter uses when registering the EHT tools. */
export const EHT_MCP_SERVER_NAME = "eht";

/** SDK API drift error, uniform across adapters. */
export function drift(provider: string, detail: string): Error {
  return new Error(`Provider "${provider}" SDK drift: ${detail}`);
}

/** Value formatting for stream chunks: strings pass through, rest JSON. */
export function formatValue(value: unknown): string {
  if (typeof value === "string") return value;
  if (value === undefined) return "";
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

/** Require a present member, reporting drift when the SDK shape changed. */
export function requireMember<T>(value: T | undefined, name: string): T {
  if (value === undefined) {
    throw new Error(`SDK drift: missing ${name}`);
  }
  return value;
}

/** Bookkeeping-only ToolSpec standing in for a Provider-native tool. */
export function nativeToolSpec(name: string): ToolSpec {
  return {
    name,
    description: "Provider-native tool (bookkeeping only)",
    inputSchema: { type: "object" },
    execute: () => {
      throw new Error(
        `Provider-native tool "${name}" is not executable from the adapter`,
      );
    },
  };
}

/**
 * Dynamic-import an SDK with a uniform failure message. The import thunk
 * keeps the literal specifier in the adapter so Deno can analyze the graph.
 */
export async function loadSdkOrThrow<T>(
  spec: string,
  load: () => Promise<T>,
): Promise<T> {
  try {
    return await load();
  } catch (err) {
    throw new Error(
      `Provider SDK "${spec}" failed to load: ${
        err instanceof Error ? err.message : String(err)
      } — run \`deno task bundle:sdks\` (ADR-0008)`,
    );
  }
}

/** Fetch session state or throw the uniform unknown-session error. */
export function requireSession<T>(
  sessions: Map<string, T>,
  nativeRef: string,
): T {
  const state = sessions.get(nativeRef);
  if (!state) throw new Error(`unknown session: ${nativeRef}`);
  return state;
}

/** ADR-0001: resume rejection while the native store is unverified. */
export function unverifiedResumeError(provider: string): Error {
  return new Error(
    `Provider "${provider}" cannot resume sessions yet: the native ` +
      "session store location/shape is unverified (ADR-0001).",
  );
}

/** The eht_plan ToolSpec from a toolsFor() list, or drift. */
export function requireEhtPlanTool(tools: ToolSpec[]): ToolSpec {
  const tool = tools.find((t) => t.name === EHT_PLAN_TOOL_NAME);
  if (!tool) throw new Error("HostContext.toolsFor() is missing eht_plan");
  return tool;
}

/** Empty native session ref → random stand-in (SDKs that return ""). */
export function nativeRefOrFallback(ref: string): string {
  return ref || crypto.randomUUID();
}

/**
 * Run the Adapter Host loop on stdio until the main process sends the
 * "die" notification or stdin closes. Never returns normally.
 */
export async function runAdapterHost(def: AdapterDef): Promise<void> {
  // Keep stdout NDJSON-clean: a chatty SDK must not corrupt the channel.
  const toStderr = (...args: unknown[]) => console.error(...args);
  console.log = toStderr;
  console.info = toStderr;
  console.debug = toStderr;

  const encoder = new TextEncoder();
  const peer = new NdjsonRpcPeer({
    send: (line) => Deno.stdout.writeSync(encoder.encode(line)),
  });

  const forward = (
    name: string,
    sessionRef?: string | (() => string),
  ) =>
  (input: unknown) =>
    peer.request("tool.execute", {
      name,
      input,
      sessionRef: typeof sessionRef === "function" ? sessionRef() : sessionRef,
    });
  // Schemas/descriptions come from the real factories; only execute is
  // replaced by the forwarder, so validation stays single-sourced in main.
  const buildTools = (
    sessionRef?: string | (() => string),
  ): ToolSpec[] => [
    { ...createHtmlTool(() => {}), execute: forward("eht_html", sessionRef) },
    {
      ...createQuestionTool(() => Promise.resolve("")),
      execute: forward("eht_question", sessionRef),
    },
    {
      ...createEhtPlanTool(() => {}),
      execute: forward("eht_plan", sessionRef),
    },
  ];

  const ctx: HostContext = {
    ehtTools: buildTools(),
    toolsFor: (sessionRef) => buildTools(sessionRef),
    toolsForLateBound: (getSessionRef) => buildTools(getSessionRef),
    emitStream: (event) => peer.notify("stream", event),
    emitStatus: (sessionRef, status) =>
      peer.notify("status", { sessionRef, status }),
    env: Deno.env.toObject(),
  };

  const driver = await def.createDriver(ctx);

  peer.onRequest("capabilities", () => def.capabilities);

  peer.onRequest("createSession", async (params) => {
    const p = (params ?? {}) as Record<string, unknown>;
    const workspacePath = requireString(p.workspacePath, "workspacePath");
    const model = p.model === undefined
      ? undefined
      : requireString(p.model, "model");
    // MCP-only Providers (ADR-0007): the main process hands over the shared
    // MCP server command + args and tool-bridge coordinates; the driver points
    // the Provider at them. Untouched for native-tool Providers.
    const mcp = p.mcp === undefined ? undefined : p.mcp as {
      command: string;
      args?: string[];
      env: Record<string, string>;
    };
    return await driver.createSession({ workspacePath, model, mcp });
  });

  peer.onRequest("resume", async (params) => {
    const p = (params ?? {}) as { session?: Session };
    if (typeof p.session !== "object" || p.session === null) {
      throw new TypeError("resume: session must be an object");
    }
    await driver.resume(p.session);
    return { ok: true };
  });

  peer.onRequest("prompt", async (params) => {
    const p = (params ?? {}) as Record<string, unknown>;
    await driver.prompt(
      requireString(p.sessionRef, "sessionRef"),
      requireString(p.text, "text"),
    );
    return { ok: true };
  });

  peer.onRequest("setPlanMode", async (params) => {
    if (!driver.setPlanMode) {
      // ADR-0004: neither removal nor deny possible → not offered.
      return { enforced: false, deniedTools: [] };
    }
    const p = (params ?? {}) as Record<string, unknown>;
    return await driver.setPlanMode(
      requireString(p.sessionRef, "sessionRef"),
      p.active === true,
    );
  });

  peer.onRequest("interrupt", async (params) => {
    const p = (params ?? {}) as Record<string, unknown>;
    await driver.interrupt?.(requireString(p.sessionRef, "sessionRef"));
    return { ok: true };
  });

  peer.onRequest("setModel", async (params) => {
    const p = (params ?? {}) as Record<string, unknown>;
    const nativeRef = requireString(p.sessionRef, "sessionRef");
    const model = requireString(p.model, "model");
    if (!driver.setModel) {
      throw new Error(
        `Provider "${def.provider}" cannot switch models mid-session`,
      );
    }
    await driver.setModel(nativeRef, model);
    return { ok: true };
  });

  peer.onNotification("die", async () => {
    await driver.dispose?.().catch(() => {});
    Deno.exit(0);
  });

  peer.notify("started", { provider: def.provider });
  await peer.attach(Deno.stdin.readable.pipeThrough(new TextDecoderStream()));
  // stdin closed: the main process is gone — exit rather than orphan.
  await driver.dispose?.().catch(() => {});
}

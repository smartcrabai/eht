/**
 * ADR-0006: Claude Adapter Host entry. Spawned by the main process as
 * `deno run -A src/adapters/claude.ts`; speaks NDJSON-RPC on stdio via
 * {@link runAdapterHost}. The Provider SDK stays behind a computed-specifier
 * dynamic import so `deno check` stays hermetic and a missing bundle fails
 * with a descriptive error (ADR-0008).
 *
 * ADR-0009: auth resolves through resolveClaudeAuth — API key by default;
 * subscription OAuth only when EHT_CLAUDE_AUTH_METHOD=subscriptionOAuth AND
 * the policy opt-in EHT_CLAUDE_OAUTH_ACK=1 (→ oauthAcknowledged) are set.
 */
import { resolveClaudeAuth } from "../auth/claude.ts";
import { applyPlanMode, EHT_PLAN_TOOL_NAME } from "../plan_mode.ts";
import type { CapabilityFlags, Session, ToolSpec } from "../types.ts";
import {
  type AdapterDriver,
  type Chunk,
  drift,
  EHT_MCP_SERVER_NAME,
  type HostContext,
  loadSdkOrThrow,
  nativeRefOrFallback,
  nativeToolSpec,
  requireSession,
  runAdapterHost,
} from "./host_kit.ts";

// Type-only: erased at runtime; deno check resolves it from npm (ADR-0008).
import type * as ClaudeSdk from "@anthropic-ai/claude-agent-sdk";
// The MCP CallToolResult the SDK's tool() handler must resolve to (single
// version in the lockfile, shared with claude-agent-sdk).
import type { CallToolResult } from "@modelcontextprotocol/sdk/types.js";

const SDK_SPEC = "@anthropic-ai/claude-agent-sdk";

/** Lazy runtime load; literal-specifier import so the return value is typed. */
function loadSdk(): Promise<typeof ClaudeSdk> {
  // Literal specifier (== SDK_SPEC): deno types the module as typeof ClaudeSdk.
  return loadSdkOrThrow(
    SDK_SPEC,
    () => import("@anthropic-ai/claude-agent-sdk"),
  );
}

/** CONTEXT.md Capability Flags for Claude (adapter contract table). */
export const CLAUDE_CAPABILITIES: CapabilityFlags = {
  supportsNativePlanMode: true, // ExitPlanMode (ADR-0004)
  supportsMidSessionModelSwitch: true,
  supportsPerToolDisable: true,
  supportsCustomToolApi: true,
  supportsPermissionCallback: true,
  nativeSessionStoreVerified: true,
};

/**
 * Best-known built-in tool names of the Claude Agent SDK. applyPlanMode only
 * matches on names, so this list exists so Plan Mode can remove write-class
 * tools and the native ExitPlanMode from the allowlist (ADR-0004).
 */
const CLAUDE_NATIVE_TOOL_NAMES: readonly string[] = [
  "Bash",
  "Edit",
  "Write",
  "NotebookEdit",
  "Read",
  "Glob",
  "Grep",
  "WebFetch",
  "WebSearch",
  "TodoWrite",
  "Task",
  "ExitPlanMode",
];

/** A push-fed async iterable of user messages for the SDK's streaming-input mode. */
class PromptStream implements AsyncIterable<ClaudeSdk.SDKUserMessage> {
  private readonly queue: ClaudeSdk.SDKUserMessage[] = [];
  private notify?: () => void;
  private closed = false;

  push(message: ClaudeSdk.SDKUserMessage): void {
    this.queue.push(message);
    this.notify?.();
  }

  close(): void {
    this.closed = true;
    this.notify?.();
  }

  [Symbol.asyncIterator](): AsyncIterator<ClaudeSdk.SDKUserMessage> {
    return {
      next: (): Promise<IteratorResult<ClaudeSdk.SDKUserMessage>> => {
        const queued = this.queue.shift();
        if (queued !== undefined) {
          return Promise.resolve({ value: queued, done: false });
        }
        if (this.closed) {
          return Promise.resolve({ value: undefined, done: true });
        }
        const { promise, resolve } = Promise.withResolvers<
          IteratorResult<ClaudeSdk.SDKUserMessage>
        >();
        this.notify = () => {
          this.notify = undefined;
          const value = this.queue.shift();
          resolve(
            value === undefined
              ? { value: undefined, done: true }
              : { value, done: false },
          );
        };
        return promise;
      },
    };
  }
}

interface LiveQuery {
  readonly promptStream: PromptStream;
  readonly query: ClaudeSdk.Query;
  readonly iterator: AsyncIterator<ClaudeSdk.SDKMessage, void>;
  /** Provider-native session id echoed on the init message (or a fallback uuid). */
  ref: string;
}

interface ClaudeSessionState {
  readonly workspacePath: string;
  model?: string;
  live: LiveQuery;
  /** Current native allowlist while Plan Mode is active; undefined = all tools. */
  allowedTools?: string[];
  /**
   * Per-session serialization chain: turns and restarts (which swap
   * session.live) queue behind each other so a restart cannot close the
   * PromptStream while a prompt() turn is mid-flight.
   */
  queue: Promise<void>;
}

/**
 * Claude AdapterDriver. Constructed with the dynamically-imported SDK object
 * injected so tests can drive it with a fake SDK (cast once at the boundary).
 */
export class ClaudeDriver implements AdapterDriver {
  private readonly sessions = new Map<string, ClaudeSessionState>();

  constructor(
    private readonly ctx: HostContext,
    private readonly sdk: typeof ClaudeSdk,
    /** Auth env from resolveClaudeAuth (ADR-0009), passed through to the SDK. */
    private readonly authEnv: Record<string, string> = {},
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
    const live = await this.openLive({
      cwd: opts.workspacePath,
      model: opts.model,
    });
    this.sessions.set(live.ref, {
      workspacePath: opts.workspacePath,
      model: opts.model,
      live,
      queue: Promise.resolve(),
    });
    return { nativeRef: live.ref };
  }

  async resume(session: Session): Promise<void> {
    // ADR-0001 passthrough: hand nativeRef to the Provider's native resume;
    // never parse or convert the native store.
    const live = await this.openLive({
      cwd: session.workspace.path,
      resume: session.nativeRef,
      ref: session.nativeRef,
    });
    this.sessions.set(session.nativeRef, {
      workspacePath: session.workspace.path,
      live,
      queue: Promise.resolve(),
    });
  }

  async prompt(nativeRef: string, text: string): Promise<void> {
    const session = requireSession(this.sessions, nativeRef);
    return await this.enqueue(session, async () => {
      this.ctx.emitStatus(nativeRef, "running");
      // Capture the live query: a queued restart swaps session.live once
      // this turn settles, and the message must reach THIS turn's stream.
      const live = session.live;
      live.promptStream.push({
        type: "user",
        message: { role: "user", content: text },
        parent_tool_use_id: null,
      });
      try {
        for (;;) {
          const { value: message, done } = await live.iterator.next();
          if (done) break;
          for (const chunk of this.chunksOf(message)) {
            this.ctx.emitStream({ sessionRef: nativeRef, ...chunk });
          }
          // A result message settles the turn (CONTEXT.md: back to Idle).
          if (message?.type === "result") break;
        }
        this.ctx.emitStatus(nativeRef, "idle");
      } catch (err) {
        this.ctx.emitStatus(nativeRef, "error");
        throw err;
      }
    });
  }

  /**
   * Serialize per-session work that touches session.live: a restart must
   * wait for the in-flight turn (and a new turn for a queued restart),
   * otherwise restart() closes the PromptStream mid-turn and the user
   * message pushed to it is lost. The chain itself never rejects, so a
   * failed turn does not wedge later work.
   */
  private enqueue<T>(
    session: ClaudeSessionState,
    fn: () => Promise<T>,
  ): Promise<T> {
    const run = session.queue.then(fn);
    session.queue = run.then(
      () => undefined,
      () => undefined,
    );
    return run;
  }

  async setPlanMode(
    nativeRef: string,
    active: boolean,
  ): Promise<{ enforced: boolean; deniedTools: string[] }> {
    const session = requireSession(this.sessions, nativeRef);
    const ehtPlanTool = this.ctx.toolsFor(nativeRef).find((t) =>
      t.name === EHT_PLAN_TOOL_NAME
    );
    if (!ehtPlanTool) {
      throw new Error("claude: eht_plan tool missing from HostContext");
    }
    const result = applyPlanMode(
      this.currentTools(nativeRef),
      CLAUDE_CAPABILITIES,
      "claude",
      active,
      ehtPlanTool,
    );
    session.allowedTools = active && result.enforced
      ? result.tools.map((t) => this.allowedName(t.name))
      : undefined;
    // supportsPerToolDisable: re-register the allowlist natively (ADR-0004).
    // The SDK takes allowedTools at query creation, so the live query is
    // replaced; resume:nativeRef keeps the conversation (nativeRef IS the
    // Provider-native session id, ADR-0001). Queued behind any in-flight
    // turn: restarting mid-prompt would drop the pushed user message.
    session.live = await this.enqueue(
      session,
      () => this.restart(session, nativeRef),
    );
    return { enforced: result.enforced, deniedTools: result.deniedTools };
  }

  async interrupt(nativeRef: string): Promise<void> {
    const session = requireSession(this.sessions, nativeRef);
    if (typeof session.live.query.interrupt !== "function") {
      throw drift("claude", "query object has no interrupt() method");
    }
    await session.live.query.interrupt();
  }

  async setModel(nativeRef: string, model: string): Promise<void> {
    const session = requireSession(this.sessions, nativeRef);
    session.model = model;
    if (typeof session.live.query.setModel === "function") {
      await session.live.query.setModel(model);
      return;
    }
    // No live setter: the next query creation picks the model up. Queued
    // behind any in-flight turn (see setPlanMode).
    session.live = await this.enqueue(
      session,
      () => this.restart(session, nativeRef),
    );
  }

  async dispose(): Promise<void> {
    for (const session of this.sessions.values()) {
      session.live.promptStream.close();
      this.closeQuietly(session.live.query);
    }
    this.sessions.clear();
  }

  /**
   * Create the SDK query in streaming-input mode and consume the init
   * message. The SDK emits init at process start, before any user message,
   * so peeking here does not race prompt().
   */
  private async openLive(opts: {
    cwd: string;
    model?: string;
    resume?: string;
    ref?: string;
    allowedTools?: string[];
  }): Promise<LiveQuery> {
    if (typeof this.sdk.query !== "function") {
      throw drift("claude", "query() export not found");
    }
    let ref = opts.ref ?? "";
    const promptStream = new PromptStream();
    const query = this.sdk.query({
      prompt: promptStream,
      options: {
        cwd: opts.cwd,
        env: this.mergedEnv(),
        mcpServers: this.buildMcpServers(() => ref),
        ...(opts.model ? { model: opts.model } : {}),
        ...(opts.resume ? { resume: opts.resume } : {}),
        ...(opts.allowedTools ? { allowedTools: opts.allowedTools } : {}),
      },
    });
    const iterator = query[Symbol.asyncIterator]();
    const first = await iterator.next();
    ref = nativeRefOrFallback(
      opts.ref ?? (first.done ? "" : this.sessionIdOf(first.value)),
    );
    return { promptStream, query, iterator, ref };
  }

  /**
   * The SDK's Options.env REPLACES the subprocess environment entirely
   * (vendored sdk.d.ts) — it is NOT merged with the parent env. Merge here
   * so PATH/HOME survive and auth vars win. When auth resolved to OAuth,
   * resolveClaudeAuth stripped ANTHROPIC_API_KEY (ADR-0009: never mix key +
   * OAuth credentials); keep it stripped in the merged env.
   */
  private mergedEnv(): Record<string, string> {
    const env = { ...this.ctx.env, ...this.authEnv };
    if (!("ANTHROPIC_API_KEY" in this.authEnv)) {
      delete env.ANTHROPIC_API_KEY;
    }
    return env;
  }

  /** Replace the live query, preserving conversation via native resume. */
  private async restart(
    session: ClaudeSessionState,
    nativeRef: string,
  ): Promise<LiveQuery> {
    session.live.promptStream.close();
    this.closeQuietly(session.live.query);
    return await this.openLive({
      cwd: session.workspacePath,
      model: session.model,
      resume: nativeRef,
      ref: nativeRef,
      allowedTools: session.allowedTools,
    });
  }

  private closeQuietly(query: ClaudeSdk.Query): void {
    try {
      query.close();
    } catch {
      // Best-effort cleanup; the host process exits anyway.
    }
  }

  /**
   * ADR-0007 native tool registration via the SDK's in-process MCP server
   * helpers. Handler closures resolve the session-bound ToolSpec
   * (ctx.toolsFor) at CALL time so tool executions carry the sessionRef that
   * only exists after the init message arrives.
   */
  private buildMcpServers(
    getRef: () => string,
  ): Record<string, ClaudeSdk.McpSdkServerConfigWithInstance> {
    if (
      typeof this.sdk.createSdkMcpServer !== "function" ||
      typeof this.sdk.tool !== "function"
    ) {
      throw drift(
        "claude",
        "createSdkMcpServer/tool exports not found; cannot register EHT tools",
      );
    }
    const tools = this.ctx.ehtTools.map((spec) =>
      this.sdk.tool(
        spec.name,
        spec.description,
        // ToolSpec.inputSchema is a JSON Schema object while the SDK's tool()
        // declares a Zod raw shape; the value is forwarded verbatim to the
        // in-process MCP server, which accepts JSON Schema — localized cast.
        spec.inputSchema as unknown as ClaudeSdk.AnyZodRawShape,
        (input) => {
          const bound = this.ctx.toolsFor(getRef()).find((t) =>
            t.name === spec.name
          );
          if (!bound) {
            return Promise.reject(
              new Error(`claude: eht tool not registered: ${spec.name}`),
            );
          }
          // EHT ToolSpec.execute resolves to unknown; the MCP CallToolResult
          // is a passthrough record, so the value is compatible at runtime.
          return bound.execute(input) as Promise<CallToolResult>;
        },
      )
    );
    return {
      [EHT_MCP_SERVER_NAME]: this.sdk.createSdkMcpServer({
        name: EHT_MCP_SERVER_NAME,
        tools,
      }),
    };
  }

  /** The native session id from the system init message ("" when absent). */
  private sessionIdOf(message: ClaudeSdk.SDKMessage): string {
    if (message.type === "system" && message.subtype === "init") {
      return message.session_id;
    }
    return "";
  }

  /** Native built-ins + EHT tools as ToolSpecs, for applyPlanMode (ADR-0004). */
  private currentTools(sessionRef: string): ToolSpec[] {
    const natives = CLAUDE_NATIVE_TOOL_NAMES.map(nativeToolSpec);
    return [...natives, ...this.ctx.toolsFor(sessionRef)];
  }

  /** EHT tools live behind the in-process MCP server: mcp__eht__<name>. */
  private allowedName(toolName: string): string {
    const isEht = this.ctx.ehtTools.some((t) => t.name === toolName);
    return isEht ? `mcp__${EHT_MCP_SERVER_NAME}__${toolName}` : toolName;
  }

  /**
   * Map one SDK message to stream chunks (CONTEXT.md Visibility categories):
   * assistant content blocks classify as text→userOutput, thinking→thought,
   * tool_use/tool_result→toolCall.
   */
  private chunksOf(message: ClaudeSdk.SDKMessage): Chunk[] {
    const chunks: Chunk[] = [];
    if (message.type === "assistant") {
      for (const block of message.message.content) {
        if (block.type === "text") {
          chunks.push({ category: "userOutput", text: block.text });
        } else if (block.type === "thinking") {
          chunks.push({ category: "thought", text: block.thinking });
        } else if (block.type === "tool_use") {
          chunks.push({
            category: "toolCall",
            text: `${block.name} ${JSON.stringify(block.input ?? {})}`,
          });
        }
      }
    } else if (message.type === "user") {
      const content = message.message.content;
      if (!Array.isArray(content)) return chunks;
      for (const block of content) {
        if (block.type === "tool_result") {
          const text = typeof block.content === "string"
            ? block.content
            : JSON.stringify(block.content ?? "");
          chunks.push({ category: "toolCall", text });
        }
      }
    }
    return chunks;
  }
}

if (import.meta.main) {
  const sdk = await loadSdk();
  const env = Deno.env.toObject();
  // ADR-0009: default apiKey; subscriptionOAuth only on explicit opt-in.
  const auth = resolveClaudeAuth(env, {
    method: env.EHT_CLAUDE_AUTH_METHOD === "subscriptionOAuth"
      ? "subscriptionOAuth"
      : "apiKey",
    oauthAcknowledged: env.EHT_CLAUDE_OAUTH_ACK === "1",
  });
  if (auth.warning) console.error(auth.warning);
  await runAdapterHost({
    provider: "claude",
    capabilities: CLAUDE_CAPABILITIES,
    createDriver: (ctx) => new ClaudeDriver(ctx, sdk, auth.env),
  });
}
